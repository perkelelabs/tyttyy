//! Command-line interface for the single `tyttyy` binary.

use std::io::{self, BufReader, BufWriter, Read, Write};
use std::net::Ipv4Addr;
use std::os::fd::{AsFd, FromRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use rustix::termios::{self, LocalModes, OptionalActions, Termios};

use crate::devices::{Device, Devices};
use crate::front;
use crate::holder::{self, AdoptConfig, HolderConfig};
use crate::listen;
use crate::osc::{BlockedKind, ProgramState, ProgramStatusReport};
use crate::paths;
use crate::proto::{
    AdoptReply, AdoptRequest, ClientReply, ClientRequest, EVENT_ALL, HolderReply, HolderRequest,
    PROTOCOL_MAJOR, PROTOCOL_MINOR, PtySize, Role, SessionEvent, SessionLifecycle, SessionSummary,
    read_frame, recv_frame_with_fd, send_frame_with_fd, write_frame,
};
use crate::remote_cli::RemoteFront;

static SIGWINCH_FLAG: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_sigwinch(_: libc::c_int) {
    SIGWINCH_FLAG.store(true, Ordering::Relaxed);
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ParsedInvocation {
    host: Option<String>,
    cmd: String,
    args: Vec<String>,
    allow_udp: bool,
    verbose: bool,
}

fn is_known_verb(s: &str) -> bool {
    matches!(
        s,
        "__holder"
            | "serve"
            | "listen"
            | "spawn"
            | "list"
            | "ls"
            | "attach"
            | "kill"
            | "forget"
            | "send"
            | "wait"
            | "history"
            | "tail"
            | "report"
            | "adopt"
            | "handoff"
            | "-h"
            | "--help"
            | "help"
            | "-V"
            | "--version"
            | "version"
    )
}

fn is_local_host(h: &str) -> bool {
    matches!(h, "localhost" | "local")
}

fn split_host_target(target: &str) -> (Option<String>, String) {
    if let Some((host, rest)) = target.split_once('/')
        && !host.is_empty()
        && !rest.is_empty()
    {
        if is_local_host(host) {
            return (None, rest.to_owned());
        }
        return (Some(host.to_owned()), rest.to_owned());
    }
    (None, target.to_owned())
}

fn parse_invocation(args: Vec<String>) -> Result<Option<ParsedInvocation>, String> {
    let mut allow_udp = true;
    let mut verbose = false;
    let mut positional_and_flags = Vec::with_capacity(args.len());
    let mut after_sep = false;

    for arg in args {
        if after_sep {
            positional_and_flags.push(arg);
            continue;
        }
        match arg.as_str() {
            "--" => {
                after_sep = true;
                positional_and_flags.push(arg);
            }
            "--no-udp" => allow_udp = false,
            "-v" | "--verbose" => verbose = true,
            _ => positional_and_flags.push(arg),
        }
    }

    let mut iter = positional_and_flags.into_iter();
    let Some(first) = iter.next() else {
        return Ok(None);
    };

    if is_known_verb(&first) {
        return Ok(Some(ParsedInvocation {
            host: None,
            cmd: first,
            args: iter.collect(),
            allow_udp,
            verbose,
        }));
    }

    if first.starts_with('-') {
        return Err(format!(
            "unknown subcommand '{first}' (run `tyttyy --help`)"
        ));
    }

    // Positional host syntax: `tyttyy localhost list`, `tyttyy user@server attach dev`.
    let Some(cmd) = iter.next() else {
        return Err(format!(
            "missing command for host '{first}' (try `tyttyy {first} list`)"
        ));
    };
    if !is_known_verb(&cmd) {
        return Err(format!(
            "unknown command '{cmd}' for host '{first}' (run `tyttyy --help`)"
        ));
    }
    let host = (!is_local_host(&first)).then_some(first);
    Ok(Some(ParsedInvocation {
        host,
        cmd,
        args: iter.collect(),
        allow_udp,
        verbose,
    }))
}

#[derive(Clone, Copy)]
struct RemoteOpts {
    allow_udp: bool,
    verbose: bool,
}

pub fn run(args: Vec<String>) -> Result<(), String> {
    let Some(inv) = parse_invocation(args)? else {
        print_usage();
        return Ok(());
    };
    let opts = RemoteOpts {
        allow_udp: inv.allow_udp,
        verbose: inv.verbose,
    };
    let host = inv.host.as_deref();
    match inv.cmd.as_str() {
        "__holder" => cmd_holder(inv.args),
        "serve" => cmd_serve(host, opts, inv.args),
        "listen" => cmd_listen(host, inv.args),
        "spawn" => cmd_spawn(host, opts, inv.args),
        "list" | "ls" => cmd_list(host, opts, inv.args),
        "attach" => cmd_attach(host, opts, inv.args),
        "kill" => cmd_kill(host, opts, inv.args),
        "forget" => cmd_forget(host, opts, inv.args),
        "send" => cmd_send(host, opts, inv.args),
        "wait" => cmd_wait(host, opts, inv.args),
        "history" => cmd_history(host, opts, inv.args),
        "tail" => cmd_tail(host, opts, inv.args),
        "report" => cmd_report(host, opts, inv.args),
        "adopt" => cmd_adopt(host, inv.args),
        "handoff" => cmd_handoff(host, inv.args),
        "-h" | "--help" | "help" => {
            print_usage();
            Ok(())
        }
        "-V" | "--version" | "version" => {
            println!(
                "tyttyy {} (protocol {PROTOCOL_MAJOR}.{PROTOCOL_MINOR})",
                env!("CARGO_PKG_VERSION")
            );
            Ok(())
        }
        other => Err(format!(
            "unknown subcommand '{other}' (run `tyttyy --help`)"
        )),
    }
}

fn print_usage() {
    eprintln!(
        "\
tyttyy - persistent terminal session daemon

Usage:
  tyttyy [HOST] serve
  tyttyy [HOST] <command> [args...]

Examples:
  tyttyy localhost list
  tyttyy user@server spawn --name dev --attach
  tyttyy user@server list
  tyttyy user@server attach dev
  tyttyy attach user@server/dev

Commands:
  spawn [--name NAME] [--cwd DIR] [--tag K=V]... [--rows N] [--cols N] [--attach|-a] [-- CMD [ARGS...]]
  serve
  listen [--port 9092] [--owner LOGIN] [--device NAME|ID]... [--devices FILE] [--tailscaled SOCKET]
  list [--json]
  attach <id-or-name> [--viewer|--readonly] [--detach-keys ctrl-p,ctrl-q|ctrl-]|none]
  kill [--signal SIG] [--forget] <id-or-name>
  forget <id-or-name>
  send <id-or-name> [--enter] <text...>
  wait <id-or-name> [--state done|idle|blocked|error|exited] [--timeout SECS]
  history <id-or-name> [--vt]
  tail <id-or-name> [--follow|-f] [--bytes N]
  report [--session ID] --state <state> [--kind <kind>] [--progress N] [--app NAME] [--title TEXT] [--msg TEXT]
  adopt --socket-fd N
  handoff --socket-fd N <id-or-name>

Global flags:
  -v, --verbose   Show UDP transport status
      --no-udp    Force SSH stdio instead of encrypted UDP"
    );
}

fn cmd_holder(args: Vec<String>) -> Result<(), String> {
    let mut id = None;
    let mut state_dir = None;
    let mut ready_fd: Option<RawFd> = None;
    let mut name = None;
    let mut cwd = None;
    let mut size = PtySize::default();
    let mut tags = Vec::new();
    let mut env = Vec::new();
    let mut command = Vec::new();
    let mut adopt_master_fd: Option<RawFd> = None;
    let mut adopt_pid: Option<u32> = None;
    let mut adopt_seed_fd: Option<RawFd> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--" => {
                command = args[i + 1..].to_vec();
                break;
            }
            "--id" => {
                i += 1;
                id = args.get(i).cloned();
            }
            "--state-dir" => {
                i += 1;
                state_dir = args.get(i).map(PathBuf::from);
            }
            "--ready-fd" => {
                i += 1;
                ready_fd = args.get(i).and_then(|v| v.parse().ok());
            }
            "--adopt-master-fd" => {
                i += 1;
                adopt_master_fd = args.get(i).and_then(|v| v.parse().ok());
            }
            "--adopt-pid" => {
                i += 1;
                adopt_pid = args.get(i).and_then(|v| v.parse().ok());
            }
            "--adopt-seed-fd" => {
                i += 1;
                adopt_seed_fd = args.get(i).and_then(|v| v.parse().ok());
            }
            "--name" => {
                i += 1;
                name = args.get(i).cloned();
            }
            "--cwd" => {
                i += 1;
                cwd = args.get(i).cloned();
            }
            "--rows" => {
                i += 1;
                if let Some(v) = args.get(i).and_then(|v| v.parse().ok()) {
                    size.rows = v;
                }
            }
            "--cols" => {
                i += 1;
                if let Some(v) = args.get(i).and_then(|v| v.parse().ok()) {
                    size.cols = v;
                }
            }
            "--pixel-width" => {
                i += 1;
                if let Some(v) = args.get(i).and_then(|v| v.parse().ok()) {
                    size.pixel_width = v;
                }
            }
            "--pixel-height" => {
                i += 1;
                if let Some(v) = args.get(i).and_then(|v| v.parse().ok()) {
                    size.pixel_height = v;
                }
            }
            "--tag" => {
                i += 1;
                if let Some((k, v)) = args.get(i).and_then(|s| s.split_once('=')) {
                    tags.push((k.to_owned(), v.to_owned()));
                }
            }
            "--env" => {
                i += 1;
                if let Some((k, v)) = args.get(i).and_then(|s| s.split_once('=')) {
                    env.push((k.to_owned(), v.to_owned()));
                }
            }
            other => return Err(format!("unknown __holder flag '{other}'")),
        }
        i += 1;
    }

    let id = id.ok_or("missing --id")?;
    if !paths::valid_session_id(&id) {
        return Err(format!("invalid session id '{id}'"));
    }
    let adopt = match (adopt_master_fd, adopt_pid) {
        (Some(master_fd), Some(child_pid)) => Some(AdoptConfig {
            master_fd,
            child_pid,
            seed_fd: adopt_seed_fd,
        }),
        (None, None) => None,
        _ => return Err("--adopt-master-fd and --adopt-pid must be provided together".into()),
    };
    let state_dir = state_dir.ok_or("missing --state-dir")?;
    holder::run_holder(HolderConfig {
        id,
        state_dir,
        ready_fd,
        name,
        cwd,
        size,
        tags,
        command,
        env,
        adopt,
    })
    .map_err(|e| e.to_string())
}

fn cmd_serve(host: Option<&str>, opts: RemoteOpts, args: Vec<String>) -> Result<(), String> {
    if let Some(h) = host {
        return crate::remote_cli::run_bridge_stdio(h, opts.allow_udp, opts.verbose);
    }
    let dir = paths::state_dir().map_err(|e| e.to_string())?;
    // `tyttyy listen` gives the connection as stdin and stdout, and says whose it is.
    let (mut socket, mut peer) = (false, None);
    let (mut listed, mut file) = (Vec::new(), None);
    let mut args = args.into_iter();
    while let Some(flag) = args.next() {
        let mut value = || args.next().ok_or(format!("missing value for {flag}"));
        match flag.as_str() {
            "--socket" => socket = true,
            "--peer-name" => peer.get_or_insert_with(Device::default).name = value()?,
            "--peer-id" => peer.get_or_insert_with(Device::default).id = value()?,
            "--device" => listed.push(value()?),
            "--devices" => file = Some(value()?.into()),
            _ => {}
        }
    }
    if let Some(device) = peer {
        let devices = Devices::new(listed, file, paths::devices_file());
        front::watch_device(devices, device);
    }
    front::run_serve(dir, socket).map_err(|e| e.to_string())
}

fn cmd_listen(host: Option<&str>, args: Vec<String>) -> Result<(), String> {
    if host.is_some() {
        return Err("listen works only on this machine".into());
    }
    let mut config = listen::Config {
        address: Ipv4Addr::LOCALHOST.into(),
        port: listen::DEFAULT_PORT,
        owner: None,
        devices: Vec::new(),
        devices_file: None,
        tailscaled: None,
        check_identity: true,
    };
    let mut args = args.into_iter();
    while let Some(flag) = args.next() {
        let mut value = || args.next().ok_or(format!("missing value for {flag}"));
        match flag.as_str() {
            "--port" => config.port = value()?.parse().map_err(|_| "invalid --port")?,
            "--owner" => config.owner = Some(value()?).filter(|owner| !owner.is_empty()),
            "--device" => config.devices.push(value()?),
            "--devices" => config.devices_file = Some(value()?.into()),
            "--tailscaled" => config.tailscaled = Some(value()?.into()),
            "--address" => config.address = value()?.parse().map_err(|_| "invalid --address")?,
            "--no-identity-check" => config.check_identity = false,
            other => return Err(format!("unknown flag '{other}'")),
        }
    }
    listen::run(config).map_err(|e| e.to_string())
}

fn cmd_spawn(host: Option<&str>, opts: RemoteOpts, args: Vec<String>) -> Result<(), String> {
    let mut name = None;
    let mut cwd = None;
    let mut tags = Vec::new();
    let mut size = current_tty_size().unwrap_or_default();
    let mut attach = false;
    let mut command = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--" => {
                command = args[i + 1..].to_vec();
                break;
            }
            "--name" => {
                i += 1;
                name = Some(args.get(i).ok_or("missing value for --name")?.clone());
            }
            "--cwd" => {
                i += 1;
                cwd = Some(args.get(i).ok_or("missing value for --cwd")?.clone());
            }
            "--tag" => {
                i += 1;
                let pair = args.get(i).ok_or("missing value for --tag")?;
                let (k, v) = pair
                    .split_once('=')
                    .ok_or_else(|| format!("invalid tag '{pair}', expected K=V"))?;
                tags.push((k.to_owned(), v.to_owned()));
            }
            "--rows" => {
                i += 1;
                size.rows = args
                    .get(i)
                    .ok_or("missing value for --rows")?
                    .parse()
                    .map_err(|_| "invalid --rows")?;
            }
            "--cols" => {
                i += 1;
                size.cols = args
                    .get(i)
                    .ok_or("missing value for --cols")?
                    .parse()
                    .map_err(|_| "invalid --cols")?;
            }
            "--attach" | "-a" => attach = true,
            other if !other.starts_with('-') => {
                command = args[i..].to_vec();
                break;
            }
            other => return Err(format!("unknown flag '{other}'")),
        }
        i += 1;
    }

    if let Some(host) = host {
        let remote = RemoteFront::connect(host, opts.allow_udp, opts.verbose)?;
        let id = match remote.call(ClientRequest::Spawn {
            name,
            command,
            cwd,
            env: Vec::new(),
            size,
            tags,
        })? {
            ClientReply::Spawned(summary) => summary.id,
            ClientReply::Failed(msg) => return Err(msg),
            _ => return Err("unexpected spawn reply".into()),
        };
        if attach {
            remote_attach_session(&remote, &id, Role::Writer, false, default_detach_keys())
        } else {
            println!("{id}");
            Ok(())
        }
    } else {
        let dir = paths::state_dir().map_err(|e| e.to_string())?;
        if cwd.is_none() {
            cwd = std::env::current_dir()
                .ok()
                .map(|p| p.to_string_lossy().into_owned());
        }
        let id = holder::spawn_holder_process(
            &dir,
            name.as_deref(),
            &command,
            cwd.as_deref(),
            &[],
            size,
            &tags,
        )
        .map_err(|e| e.to_string())?;
        if attach {
            attach_session(&dir, &id, Role::Writer, false, default_detach_keys())
        } else {
            println!("{id}");
            Ok(())
        }
    }
}

fn cmd_list(host: Option<&str>, opts: RemoteOpts, args: Vec<String>) -> Result<(), String> {
    let json = args.iter().any(|a| a == "--json");
    let sessions = if let Some(host) = host {
        let remote = RemoteFront::connect(host, opts.allow_udp, opts.verbose)?;
        match remote.call(ClientRequest::Sessions)? {
            ClientReply::Sessions(list) => list,
            ClientReply::Failed(msg) => return Err(msg),
            _ => return Err("unexpected sessions reply".into()),
        }
    } else {
        let dir = paths::state_dir().map_err(|e| e.to_string())?;
        front::list_sessions(&dir).map_err(|e| e.to_string())?
    };
    print_sessions(sessions, json);
    Ok(())
}

fn print_sessions(sessions: Vec<SessionSummary>, json: bool) {
    if json {
        println!("{}", sessions_to_json(&sessions));
        return;
    }
    if sessions.is_empty() {
        return;
    }
    println!(
        "{:<16}  {:<12}  {:<12}  {:<10}  {:<8}  COMMAND",
        "ID", "NAME", "STATE", "STATUS", "ATTACHED"
    );
    for s in sessions {
        let name = s.name.as_deref().unwrap_or("-");
        let state = match s.state {
            SessionLifecycle::Running => "running".to_owned(),
            SessionLifecycle::Exited(st) => {
                if let Some(code) = st.code {
                    format!("exit({code})")
                } else if let Some(sig) = st.signal {
                    format!("sig({sig})")
                } else {
                    "exited".to_owned()
                }
            }
        };
        let status = s.status.as_ref().map(|r| r.state.as_str()).unwrap_or("-");
        let attached = format!("{}w/{}v", u8::from(s.has_writer), s.viewer_count);
        let cmd = s.command.join(" ");
        println!(
            "{:<16}  {:<12}  {:<12}  {:<10}  {:<8}  {}",
            s.id, name, state, status, attached, cmd
        );
    }
}

/// Default detach sequence: `Ctrl+P, Ctrl+Q` (Docker/Podman style).
fn default_detach_keys() -> Vec<u8> {
    vec![0x10, 0x11]
}

/// Timeout after which a partial detach prefix (for example a lone `Ctrl+P`) is flushed
/// to the PTY so programs that use that key keep working.
const DETACH_PREFIX_TIMEOUT: Duration = Duration::from_millis(1500);

/// Parse a comma-separated detach key specification such as `ctrl-p,ctrl-q`, `ctrl-]`,
/// `ctrl-a,d`, or `none`.
pub fn parse_detach_keys(spec: &str) -> Result<Vec<u8>, String> {
    let trimmed = spec.trim();
    if trimmed.eq_ignore_ascii_case("none") || trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for raw in trimmed.split(',') {
        let token = raw.trim().to_ascii_lowercase();
        if let Some(rest) = token.strip_prefix("ctrl-") {
            if rest.len() != 1 {
                return Err(format!("invalid detach key '{raw}'"));
            }
            let ch = rest.as_bytes()[0];
            let byte = match ch {
                b'a'..=b'z' => ch - b'a' + 1,
                b'[' => 0x1b,
                b'\\' => 0x1c,
                b']' => 0x1d,
                b'^' => 0x1e,
                b'_' => 0x1f,
                _ => return Err(format!("invalid detach key '{raw}'")),
            };
            out.push(byte);
        } else if token.len() == 1 && token.is_ascii() {
            out.push(token.as_bytes()[0]);
        } else {
            return Err(format!("invalid detach key '{raw}'"));
        }
    }
    Ok(out)
}

/// Pure streaming filter for multi-byte detach key sequences.
#[derive(Clone, Debug)]
pub struct DetachFilter {
    seq: Vec<u8>,
    matched: usize,
    matched_since: Option<Instant>,
}

impl DetachFilter {
    pub fn new(seq: Vec<u8>) -> Self {
        Self {
            seq,
            matched: 0,
            matched_since: None,
        }
    }

    /// Feed input bytes and return `(bytes_to_forward, detached)`.
    pub fn feed(&mut self, input: &[u8], now: Instant) -> (Vec<u8>, bool) {
        if self.seq.is_empty() {
            return (input.to_vec(), false);
        }
        let mut forward = Vec::with_capacity(input.len());
        for &b in input {
            if b == self.seq[self.matched] {
                if self.matched == 0 {
                    self.matched_since = Some(now);
                }
                self.matched += 1;
                if self.matched == self.seq.len() {
                    self.matched = 0;
                    self.matched_since = None;
                    return (forward, true);
                }
            } else if self.matched > 0 {
                let mut candidate = self.seq[..self.matched].to_vec();
                candidate.push(b);
                let mut keep = 0;
                for len in (1..=candidate.len().min(self.seq.len())).rev() {
                    if candidate.ends_with(&self.seq[..len]) {
                        keep = len;
                        break;
                    }
                }
                let flush_len = candidate.len() - keep;
                forward.extend_from_slice(&candidate[..flush_len]);
                self.matched = keep;
                self.matched_since = (keep > 0).then_some(now);
            } else {
                forward.push(b);
            }
        }
        (forward, false)
    }

    /// Flush buffered prefix bytes if they have waited at least `timeout`.
    pub fn flush_expired(&mut self, now: Instant, timeout: Duration) -> Vec<u8> {
        if self.matched == 0 {
            return Vec::new();
        }
        let Some(since) = self.matched_since else {
            return Vec::new();
        };
        if now.saturating_duration_since(since) >= timeout {
            let out = self.seq[..self.matched].to_vec();
            self.matched = 0;
            self.matched_since = None;
            out
        } else {
            Vec::new()
        }
    }
}

fn resolve_host_and_target(host: Option<&str>, raw_target: &str) -> (Option<String>, String) {
    if let Some(h) = host {
        return (Some(h.to_owned()), raw_target.to_owned());
    }
    split_host_target(raw_target)
}

fn cmd_attach(host: Option<&str>, opts: RemoteOpts, args: Vec<String>) -> Result<(), String> {
    let mut target = None;
    let mut role = Role::Writer;
    let mut force_writer = false;
    let mut detach_keys = default_detach_keys();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--viewer" | "--readonly" => role = Role::Viewer,
            "--force-writer" => force_writer = true,
            "--detach-key" | "--detach-keys" => {
                i += 1;
                let spec = args.get(i).ok_or("missing value for --detach-keys")?;
                detach_keys = parse_detach_keys(spec)?;
            }
            other if !other.starts_with('-') && target.is_none() => {
                target = Some(other.to_owned());
            }
            other => return Err(format!("unexpected argument '{other}'")),
        }
        i += 1;
    }

    let raw_target = target.ok_or("usage: tyttyy [HOST] attach <id-or-name>")?;
    let (eff_host, session_target) = resolve_host_and_target(host, &raw_target);
    if let Some(h) = eff_host {
        let remote = RemoteFront::connect(&h, opts.allow_udp, opts.verbose)?;
        remote_attach_session(&remote, &session_target, role, force_writer, detach_keys)
    } else {
        let dir = paths::state_dir().map_err(|e| e.to_string())?;
        attach_session(&dir, &session_target, role, force_writer, detach_keys)
    }
}

fn remote_attach_session(
    remote: &RemoteFront,
    target: &str,
    role: Role,
    force_writer: bool,
    detach_keys: Vec<u8>,
) -> Result<(), String> {
    let _ = remote.call(ClientRequest::Subscribe { events: EVENT_ALL })?;
    let (session_id, effective_role, offset, snapshot, replay) =
        match remote.call(ClientRequest::Attach {
            session: target.to_owned(),
            role,
            from_offset: 0,
            force_writer,
            want_snapshot: true,
            client_key: remote.client_key().to_owned(),
        })? {
            ClientReply::Attached {
                session,
                role,
                offset,
                snapshot,
                replay,
                ..
            } => (session, role, offset, snapshot, replay),
            ClientReply::Failed(msg) => return Err(msg),
            _ => return Err("unexpected attach reply".into()),
        };

    {
        let mut stdout = io::stdout();
        if let Some(snap) = snapshot {
            let _ = stdout.write_all(&snap);
        }
        if !replay.is_empty() {
            let _ = stdout.write_all(&replay);
        }
        let _ = stdout.flush();
    }
    remote.note_attach_offset(&session_id, offset);
    let _ = remote.send(&ClientRequest::Ack {
        session: session_id.clone(),
        offset,
    });

    let _raw_guard = RawModeGuard::enter();
    unsafe {
        libc::signal(
            libc::SIGWINCH,
            handle_sigwinch as *const () as libc::sighandler_t,
        );
    }
    let next_seq = AtomicU64::new(1);
    if effective_role == Role::Writer
        && let Some(size) = current_tty_size()
    {
        let seq = next_seq.fetch_add(1, Ordering::Relaxed);
        let _ = remote.send(&ClientRequest::Resize {
            session: session_id.clone(),
            seq,
            size,
        });
    }

    let mut stdin = io::stdin();
    let mut stdout = io::stdout();
    let mut buf = [0u8; 4096];
    let mut detach_filter = DetachFilter::new(detach_keys);

    loop {
        if SIGWINCH_FLAG.swap(false, Ordering::Relaxed)
            && effective_role == Role::Writer
            && let Some(size) = current_tty_size()
        {
            let seq = next_seq.fetch_add(1, Ordering::Relaxed);
            if remote
                .send(&ClientRequest::Resize {
                    session: session_id.clone(),
                    seq,
                    size,
                })
                .is_err()
            {
                break;
            }
        }

        let expired = detach_filter.flush_expired(Instant::now(), DETACH_PREFIX_TIMEOUT);
        if !expired.is_empty() && effective_role == Role::Writer {
            let seq = next_seq.fetch_add(1, Ordering::Relaxed);
            if remote
                .send_reliable_input(&session_id, seq, expired)
                .is_err()
            {
                break;
            }
        }

        // Drain incoming remote output/events without blocking stdin polling.
        let mut exited = false;
        while let Ok(Some(ev)) = remote.recv_event_timeout(Duration::from_millis(0)) {
            match ev {
                ClientReply::Output {
                    session,
                    offset,
                    data,
                    ..
                } if session == session_id => {
                    remote.check_gap_fill(&session, offset, data.len());
                    if stdout.write_all(&data).is_err() || stdout.flush().is_err() {
                        exited = true;
                        break;
                    }
                    let _ = remote.send(&ClientRequest::Ack { session, offset });
                }
                ClientReply::Resync {
                    session,
                    offset,
                    snapshot,
                    ..
                } if session == session_id => {
                    remote.note_attach_offset(&session, offset);
                    if stdout.write_all(&snapshot).is_err() || stdout.flush().is_err() {
                        exited = true;
                        break;
                    }
                    let _ = remote.send(&ClientRequest::Ack { session, offset });
                }
                ClientReply::Event(SessionEvent::Exited { session, .. })
                    if session == session_id =>
                {
                    exited = true;
                    break;
                }
                _ => {}
            }
        }
        if exited {
            break;
        }

        remote.tick();

        let mut pfd = libc::pollfd {
            fd: libc::STDIN_FILENO,
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, 20) };
        if rc <= 0 {
            continue;
        }
        match stdin.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let (forward, should_detach) = detach_filter.feed(&buf[..n], Instant::now());
                if !forward.is_empty() && effective_role == Role::Writer {
                    let seq = next_seq.fetch_add(1, Ordering::Relaxed);
                    if remote
                        .send_reliable_input(&session_id, seq, forward)
                        .is_err()
                    {
                        break;
                    }
                }
                if should_detach {
                    break;
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }

    let _ = remote.send(&ClientRequest::Detach {
        session: session_id,
    });
    if io::IsTerminal::is_terminal(&io::stdout()) {
        let _ = io::stdout().write_all(b"\x1b[?25h");
        let _ = io::stdout().flush();
    }
    Ok(())
}

fn attach_session(
    state_dir: &Path,
    target: &str,
    role: Role,
    force_writer: bool,
    detach_keys: Vec<u8>,
) -> Result<(), String> {
    let (id, sock_path) = front::resolve_session_socket(state_dir, target)?;
    let (stream, _) = holder::connect_holder(&sock_path).map_err(|e| e.to_string())?;
    let read_stream = stream.try_clone().map_err(|e| e.to_string())?;
    let writer = Arc::new(Mutex::new(BufWriter::new(stream)));
    let next_seq = Arc::new(AtomicU64::new(1));

    // Request attach with snapshot, and subscribe so we always receive Exited even on older holders.
    {
        let (tag, body) = HolderRequest::Attach {
            role,
            from_offset: 0,
            force_writer,
            want_snapshot: true,
            client_key: String::new(),
        }
        .encode();
        write_frame(&mut *writer.lock(), tag, 2, &body).map_err(|e| e.to_string())?;
        let (tag, body) = HolderRequest::Subscribe { enabled: true }.encode();
        let _ = write_frame(&mut *writer.lock(), tag, 0, &body);
    }

    let mut r = BufReader::new(read_stream);
    let effective_role = loop {
        let frame = read_frame(&mut r)
            .map_err(|e| e.to_string())?
            .ok_or("holder closed during attach")?;
        let Some(reply) = HolderReply::decode(frame.tag, &frame.body).map_err(|e| e.to_string())?
        else {
            continue;
        };
        if frame.req_id != 2 {
            continue;
        }
        match reply {
            HolderReply::Attached {
                role,
                snapshot,
                replay,
                offset,
                ..
            } => {
                let mut stdout = io::stdout();
                if let Some(snap) = snapshot {
                    let _ = stdout.write_all(&snap);
                }
                if !replay.is_empty() {
                    let _ = stdout.write_all(&replay);
                }
                let _ = stdout.flush();
                let (tag, body) = HolderRequest::Ack { offset }.encode();
                let _ = write_frame(&mut *writer.lock(), tag, 0, &body);
                break role;
            }
            HolderReply::Failed(msg) => return Err(msg),
            _ => return Err("unexpected attach reply".into()),
        }
    };

    // Put local terminal in raw mode if stdin is a tty.
    let _raw_guard = RawModeGuard::enter();
    unsafe {
        libc::signal(
            libc::SIGWINCH,
            handle_sigwinch as *const () as libc::sighandler_t,
        );
    }
    if effective_role == Role::Writer
        && let Some(size) = current_tty_size()
    {
        let seq = next_seq.fetch_add(1, Ordering::Relaxed);
        let (tag, body) = HolderRequest::Resize { seq, size }.encode();
        let _ = write_frame(&mut *writer.lock(), tag, 0, &body);
    }

    let done = Arc::new(AtomicBool::new(false));
    let reader_done = done.clone();
    let reader_writer = writer.clone();
    let reader_thread = thread::spawn(move || {
        let mut stdout = io::stdout();
        while !reader_done.load(Ordering::Relaxed) {
            let Ok(Some(frame)) = read_frame(&mut r) else {
                break;
            };
            let Ok(Some(msg)) = HolderReply::decode(frame.tag, &frame.body) else {
                continue;
            };
            match msg {
                HolderReply::Output { offset, data, .. } => {
                    if stdout.write_all(&data).is_err() || stdout.flush().is_err() {
                        break;
                    }
                    let (tag, body) = HolderRequest::Ack { offset }.encode();
                    let _ = write_frame(&mut *reader_writer.lock(), tag, 0, &body);
                }
                HolderReply::Resync {
                    offset, snapshot, ..
                } => {
                    if stdout.write_all(&snapshot).is_err() || stdout.flush().is_err() {
                        break;
                    }
                    let (tag, body) = HolderRequest::Ack { offset }.encode();
                    let _ = write_frame(&mut *reader_writer.lock(), tag, 0, &body);
                }
                HolderReply::Event(SessionEvent::Exited { .. }) => {
                    break;
                }
                _ => {}
            }
        }
        reader_done.store(true, Ordering::Relaxed);
    });

    // Forward stdin bytes and SIGWINCH resizes.
    let mut stdin = io::stdin();
    let mut buf = [0u8; 4096];
    let mut detach_filter = DetachFilter::new(detach_keys);
    let _ = id;
    while !done.load(Ordering::Relaxed) {
        if SIGWINCH_FLAG.swap(false, Ordering::Relaxed)
            && effective_role == Role::Writer
            && let Some(size) = current_tty_size()
        {
            let seq = next_seq.fetch_add(1, Ordering::Relaxed);
            let (tag, body) = HolderRequest::Resize { seq, size }.encode();
            if write_frame(&mut *writer.lock(), tag, 0, &body).is_err() {
                break;
            }
        }
        let expired = detach_filter.flush_expired(Instant::now(), DETACH_PREFIX_TIMEOUT);
        if !expired.is_empty() && effective_role == Role::Writer {
            let seq = next_seq.fetch_add(1, Ordering::Relaxed);
            let (tag, body) = HolderRequest::Input { seq, data: expired }.encode();
            if write_frame(&mut *writer.lock(), tag, 0, &body).is_err() {
                break;
            }
        }
        let mut pfd = libc::pollfd {
            fd: libc::STDIN_FILENO,
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, 50) };
        if rc <= 0 {
            continue;
        }
        match stdin.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let (forward, should_detach) = detach_filter.feed(&buf[..n], Instant::now());
                if !forward.is_empty() && effective_role == Role::Writer {
                    let seq = next_seq.fetch_add(1, Ordering::Relaxed);
                    let (tag, body) = HolderRequest::Input { seq, data: forward }.encode();
                    if write_frame(&mut *writer.lock(), tag, 0, &body).is_err() {
                        break;
                    }
                }
                if should_detach {
                    break;
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }

    done.store(true, Ordering::Relaxed);
    let (tag, body) = HolderRequest::Detach.encode();
    let _ = write_frame(&mut *writer.lock(), tag, 0, &body);
    let _ = reader_thread.join();
    if io::IsTerminal::is_terminal(&io::stdout()) {
        let _ = io::stdout().write_all(b"\x1b[?25h");
        let _ = io::stdout().flush();
    }
    Ok(())
}

fn cmd_kill(host: Option<&str>, opts: RemoteOpts, args: Vec<String>) -> Result<(), String> {
    let mut signal = libc::SIGTERM;
    let mut forget = false;
    let mut target = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--signal" | "-s" => {
                i += 1;
                let s = args.get(i).ok_or("missing value for --signal")?;
                signal = parse_signal(s)?;
            }
            "--forget" => forget = true,
            other if !other.starts_with('-') && target.is_none() => target = Some(other.to_owned()),
            other => return Err(format!("unexpected argument '{other}'")),
        }
        i += 1;
    }

    let raw_target =
        target.ok_or("usage: tyttyy [HOST] kill [--signal SIG] [--forget] <id-or-name>")?;
    let (eff_host, session_target) = resolve_host_and_target(host, &raw_target);
    if let Some(h) = eff_host {
        let remote = RemoteFront::connect(&h, opts.allow_udp, opts.verbose)?;
        match remote.call(ClientRequest::Kill {
            session: session_target.clone(),
            signal,
        })? {
            ClientReply::Ok => {}
            ClientReply::Failed(msg) => {
                let already_exited = forget
                    && matches!(
                        remote.call(ClientRequest::Sessions),
                        Ok(ClientReply::Sessions(list)) if paths::resolve_session_id(&list, &session_target)
                            .is_ok_and(|s| !matches!(s.state, SessionLifecycle::Running))
                    );
                if !already_exited {
                    return Err(msg);
                }
            }
            _ => return Err("unexpected kill reply".into()),
        }
        if forget {
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                if let Ok(ClientReply::Sessions(list)) = remote.call(ClientRequest::Sessions) {
                    match paths::resolve_session_id(&list, &session_target) {
                        Ok(info) if !matches!(info.state, SessionLifecycle::Running) => {
                            let _ = remote.call(ClientRequest::Forget {
                                session: info.id.clone(),
                            });
                            return Ok(());
                        }
                        Ok(_) => thread::sleep(Duration::from_millis(25)),
                        Err(_) => return Ok(()),
                    }
                }
            }
        }
        return Ok(());
    }

    let dir = paths::state_dir().map_err(|e| e.to_string())?;
    let (_, path) = front::resolve_session_socket(&dir, &session_target)?;
    match front::call_holder(&path, HolderRequest::Kill { signal }).map_err(|e| e.to_string())? {
        HolderReply::Ok => {}
        HolderReply::Failed(msg) => {
            let already_exited = forget
                && holder::query_holder_info(&path)
                    .is_ok_and(|info| !matches!(info.state, SessionLifecycle::Running));
            if !already_exited {
                return Err(msg);
            }
        }
        _ => return Err("unexpected kill reply".into()),
    }
    if forget {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            match holder::query_holder_info(&path) {
                Ok(info) if !matches!(info.state, SessionLifecycle::Running) => {
                    let _ = front::call_holder(&path, HolderRequest::Forget);
                    return Ok(());
                }
                Ok(_) => thread::sleep(Duration::from_millis(25)),
                Err(_) => return Ok(()),
            }
        }
    }
    Ok(())
}

fn cmd_forget(host: Option<&str>, opts: RemoteOpts, args: Vec<String>) -> Result<(), String> {
    let raw_target = args
        .first()
        .ok_or("usage: tyttyy [HOST] forget <id-or-name>")?;
    let (eff_host, session_target) = resolve_host_and_target(host, raw_target);
    if let Some(h) = eff_host {
        let remote = RemoteFront::connect(&h, opts.allow_udp, opts.verbose)?;
        return match remote.call(ClientRequest::Forget {
            session: session_target,
        })? {
            ClientReply::Ok => Ok(()),
            ClientReply::Failed(msg) => Err(msg),
            _ => Err("unexpected forget reply".into()),
        };
    }

    let dir = paths::state_dir().map_err(|e| e.to_string())?;
    let (_, path) = front::resolve_session_socket(&dir, &session_target)?;
    match front::call_holder(&path, HolderRequest::Forget).map_err(|e| e.to_string())? {
        HolderReply::Ok => Ok(()),
        HolderReply::Failed(msg) => Err(msg),
        _ => Err("unexpected forget reply".into()),
    }
}

fn cmd_send(host: Option<&str>, opts: RemoteOpts, args: Vec<String>) -> Result<(), String> {
    let mut enter = false;
    let mut target = None;
    let mut parts = Vec::new();
    for arg in args {
        if arg == "--enter" && parts.is_empty() {
            enter = true;
        } else if target.is_none() {
            target = Some(arg);
        } else {
            parts.push(arg);
        }
    }
    let raw_target = target.ok_or("usage: tyttyy [HOST] send <id-or-name> [--enter] <text...>")?;
    let mut text = parts.join(" ");
    if enter {
        text.push('\r');
    }

    let (eff_host, session_target) = resolve_host_and_target(host, &raw_target);
    if let Some(h) = eff_host {
        let remote = RemoteFront::connect(&h, opts.allow_udp, opts.verbose)?;
        let sid = match remote.call(ClientRequest::Attach {
            session: session_target,
            role: Role::Writer,
            from_offset: 0,
            force_writer: false,
            want_snapshot: false,
            client_key: remote.client_key().to_owned(),
        })? {
            ClientReply::Attached { session, .. } => session,
            ClientReply::Failed(msg) => return Err(msg),
            _ => return Err("unexpected attach reply".into()),
        };
        match remote.call(ClientRequest::Input {
            session: sid.clone(),
            seq: 1,
            data: text.into_bytes(),
        })? {
            ClientReply::Ok => {}
            ClientReply::Failed(msg) => return Err(msg),
            _ => return Err("unexpected input reply".into()),
        }
        let _ = remote.call(ClientRequest::Detach { session: sid });
        return Ok(());
    }

    let dir = paths::state_dir().map_err(|e| e.to_string())?;
    let (_, path) = front::resolve_session_socket(&dir, &session_target)?;
    let (stream, _) = holder::connect_holder(&path).map_err(|e| e.to_string())?;
    let mut w = BufWriter::new(stream.try_clone().map_err(|e| e.to_string())?);
    let mut r = BufReader::new(stream);

    let (tag, body) = HolderRequest::Attach {
        role: Role::Writer,
        from_offset: 0,
        force_writer: false,
        want_snapshot: false,
        client_key: String::new(),
    }
    .encode();
    write_frame(&mut w, tag, 2, &body).map_err(|e| e.to_string())?;
    wait_req_reply(&mut r, 2)?;

    let (tag, body) = HolderRequest::Input {
        seq: 1,
        data: text.into_bytes(),
    }
    .encode();
    write_frame(&mut w, tag, 3, &body).map_err(|e| e.to_string())?;
    match wait_req_reply(&mut r, 3)? {
        HolderReply::Ok => {}
        HolderReply::Failed(msg) => return Err(msg),
        _ => return Err("unexpected input reply".into()),
    }

    let (tag, body) = HolderRequest::Detach.encode();
    let _ = write_frame(&mut w, tag, 4, &body);
    Ok(())
}

fn cmd_wait(host: Option<&str>, opts: RemoteOpts, args: Vec<String>) -> Result<(), String> {
    let mut target = None;
    let mut desired = "done".to_owned();
    let mut timeout_secs: Option<u64> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--state" => {
                i += 1;
                desired = args.get(i).ok_or("missing value for --state")?.clone();
            }
            "--timeout" => {
                i += 1;
                timeout_secs = Some(
                    args.get(i)
                        .ok_or("missing value for --timeout")?
                        .parse()
                        .map_err(|_| "invalid --timeout")?,
                );
            }
            other if !other.starts_with('-') && target.is_none() => target = Some(other.to_owned()),
            other => return Err(format!("unexpected argument '{other}'")),
        }
        i += 1;
    }

    let raw_target = target.ok_or(
        "usage: tyttyy [HOST] wait <id-or-name> [--state done|idle|blocked|error|exited] [--timeout SECS]",
    )?;
    let (eff_host, session_target) = resolve_host_and_target(host, &raw_target);
    if let Some(h) = eff_host {
        let remote = RemoteFront::connect(&h, opts.allow_udp, opts.verbose)?;
        let _ = remote.call(ClientRequest::Subscribe { events: EVENT_ALL })?;
        let sessions = match remote.call(ClientRequest::Sessions)? {
            ClientReply::Sessions(list) => list,
            ClientReply::Failed(msg) => return Err(msg),
            _ => return Err("unexpected sessions reply".into()),
        };
        let summary = paths::resolve_session_id(&sessions, &session_target)?;
        if matches_wait(summary, &desired) {
            return Ok(());
        }
        let sid = summary.id.clone();
        let deadline = timeout_secs.map(|s| Instant::now() + Duration::from_secs(s));
        loop {
            if let Some(d) = deadline
                && Instant::now() >= d
            {
                return Err(format!("timed out waiting for state '{desired}'"));
            }
            match remote.recv_event_timeout(Duration::from_millis(200))? {
                Some(ClientReply::Event(SessionEvent::Exited { session, .. }))
                    if session == sid =>
                {
                    return Ok(());
                }
                Some(ClientReply::Event(SessionEvent::StatusChanged {
                    session,
                    status: Some(ref st),
                })) if session == sid && st.state.as_str() == desired => {
                    return Ok(());
                }
                _ => {}
            }
        }
    }

    let dir = paths::state_dir().map_err(|e| e.to_string())?;
    let (_, path) = front::resolve_session_socket(&dir, &session_target)?;
    let (stream, _) = holder::connect_holder(&path).map_err(|e| e.to_string())?;
    stream
        .set_read_timeout(Some(Duration::from_millis(200)))
        .map_err(|e| e.to_string())?;
    let mut w = BufWriter::new(stream.try_clone().map_err(|e| e.to_string())?);
    let mut r = BufReader::new(stream);

    // Subscribe first so we cannot miss transitions between Info and waiting.
    let (tag, body) = HolderRequest::Subscribe { enabled: true }.encode();
    write_frame(&mut w, tag, 2, &body).map_err(|e| e.to_string())?;
    let _ = wait_req_reply(&mut r, 2)?;

    let (tag, body) = HolderRequest::Info.encode();
    write_frame(&mut w, tag, 3, &body).map_err(|e| e.to_string())?;
    if let HolderReply::Info(summary) = wait_req_reply(&mut r, 3)?
        && matches_wait(&summary, &desired)
    {
        return Ok(());
    }

    let deadline = timeout_secs.map(|s| Instant::now() + Duration::from_secs(s));
    loop {
        if let Some(d) = deadline
            && Instant::now() >= d
        {
            return Err(format!("timed out waiting for state '{desired}'"));
        }
        match read_frame(&mut r) {
            Ok(Some(frame)) => {
                if let Ok(Some(HolderReply::Event(ev))) =
                    HolderReply::decode(frame.tag, &frame.body)
                {
                    match ev {
                        SessionEvent::Exited { .. } => return Ok(()),
                        SessionEvent::StatusChanged {
                            status: Some(ref st),
                            ..
                        } if st.state.as_str() == desired => return Ok(()),
                        _ => {}
                    }
                }
            }
            Ok(None) => return Ok(()),
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            Err(err) => return Err(err.to_string()),
        }
    }
}

fn matches_wait(summary: &SessionSummary, desired: &str) -> bool {
    if matches!(summary.state, SessionLifecycle::Exited(_)) {
        return true;
    }
    summary
        .status
        .as_ref()
        .is_some_and(|st| st.state.as_str() == desired)
}

fn cmd_history(host: Option<&str>, opts: RemoteOpts, args: Vec<String>) -> Result<(), String> {
    let vt = args.iter().any(|a| a == "--vt");
    let raw_target = args
        .iter()
        .find(|a| !a.starts_with('-'))
        .ok_or("usage: tyttyy [HOST] history <id-or-name> [--vt]")?;
    let (eff_host, session_target) = resolve_host_and_target(host, raw_target);
    let data = if let Some(h) = eff_host {
        let remote = RemoteFront::connect(&h, opts.allow_udp, opts.verbose)?;
        match remote.call(ClientRequest::History {
            session: session_target,
            vt,
        })? {
            ClientReply::History { data, .. } => data,
            ClientReply::Failed(msg) => return Err(msg),
            _ => return Err("unexpected history reply".into()),
        }
    } else {
        let dir = paths::state_dir().map_err(|e| e.to_string())?;
        let (_, path) = front::resolve_session_socket(&dir, &session_target)?;
        match front::call_holder(&path, HolderRequest::History { vt }).map_err(|e| e.to_string())? {
            HolderReply::History(data) => data,
            HolderReply::Failed(msg) => return Err(msg),
            _ => return Err("unexpected history reply".into()),
        }
    };
    io::stdout().write_all(&data).map_err(|e| e.to_string())?;
    io::stdout().flush().map_err(|e| e.to_string())
}

fn cmd_tail(host: Option<&str>, opts: RemoteOpts, args: Vec<String>) -> Result<(), String> {
    let mut follow = false;
    let mut bytes_limit: Option<usize> = None;
    let mut target = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--follow" | "-f" => follow = true,
            "--bytes" | "-n" => {
                i += 1;
                bytes_limit = Some(
                    args.get(i)
                        .ok_or("missing value for --bytes")?
                        .parse()
                        .map_err(|_| "invalid --bytes")?,
                );
            }
            other if !other.starts_with('-') && target.is_none() => target = Some(other.to_owned()),
            other => return Err(format!("unexpected argument '{other}'")),
        }
        i += 1;
    }
    let raw_target =
        target.ok_or("usage: tyttyy [HOST] tail <id-or-name> [--follow|-f] [--bytes N]")?;
    let (eff_host, session_target) = resolve_host_and_target(host, &raw_target);
    if let Some(h) = eff_host {
        let remote = RemoteFront::connect(&h, opts.allow_udp, opts.verbose)?;
        if follow {
            let _ = remote.call(ClientRequest::Subscribe { events: EVENT_ALL })?;
        }
        let mut stdout = io::stdout();
        let (sid, offset) = match remote.call(ClientRequest::Attach {
            session: session_target,
            role: Role::Viewer,
            from_offset: 0,
            force_writer: false,
            want_snapshot: false,
            client_key: remote.client_key().to_owned(),
        })? {
            ClientReply::Attached {
                session,
                replay,
                offset,
                ..
            } => {
                let slice = match bytes_limit {
                    Some(limit) if replay.len() > limit => &replay[replay.len() - limit..],
                    _ => &replay,
                };
                let _ = stdout.write_all(slice);
                let _ = stdout.flush();
                (session, offset)
            }
            ClientReply::Failed(msg) => return Err(msg),
            _ => return Err("unexpected attach reply".into()),
        };
        if !follow {
            let _ = remote.send(&ClientRequest::Detach { session: sid });
            return Ok(());
        }
        let _ = remote.send(&ClientRequest::Ack {
            session: sid.clone(),
            offset,
        });
        loop {
            match remote.recv_event_timeout(Duration::from_millis(200))? {
                Some(ClientReply::Output {
                    session,
                    offset,
                    data,
                    ..
                }) if session == sid => {
                    if stdout.write_all(&data).is_err() || stdout.flush().is_err() {
                        break;
                    }
                    let _ = remote.send(&ClientRequest::Ack { session, offset });
                }
                Some(ClientReply::Event(SessionEvent::Exited { session, .. }))
                    if session == sid =>
                {
                    break;
                }
                _ => remote.tick(),
            }
        }
        return Ok(());
    }

    let dir = paths::state_dir().map_err(|e| e.to_string())?;
    let (_, path) = front::resolve_session_socket(&dir, &session_target)?;
    let (stream, _) = holder::connect_holder(&path).map_err(|e| e.to_string())?;
    let mut w = BufWriter::new(stream.try_clone().map_err(|e| e.to_string())?);
    let mut r = BufReader::new(stream);

    let (tag, body) = HolderRequest::Attach {
        role: Role::Viewer,
        from_offset: 0,
        force_writer: false,
        want_snapshot: false,
        client_key: String::new(),
    }
    .encode();
    write_frame(&mut w, tag, 2, &body).map_err(|e| e.to_string())?;

    let mut stdout = io::stdout();
    let offset = match wait_req_reply(&mut r, 2)? {
        HolderReply::Attached { replay, offset, .. } => {
            let slice = match bytes_limit {
                Some(limit) if replay.len() > limit => &replay[replay.len() - limit..],
                _ => &replay,
            };
            let _ = stdout.write_all(slice);
            let _ = stdout.flush();
            offset
        }
        HolderReply::Failed(msg) => return Err(msg),
        _ => return Err("unexpected attach reply".into()),
    };

    if !follow {
        let (tag, body) = HolderRequest::Detach.encode();
        let _ = write_frame(&mut w, tag, 0, &body);
        return Ok(());
    }

    let (tag, body) = HolderRequest::Ack { offset }.encode();
    let _ = write_frame(&mut w, tag, 0, &body);
    let (tag, body) = HolderRequest::Subscribe { enabled: true }.encode();
    let _ = write_frame(&mut w, tag, 0, &body);

    while let Ok(Some(frame)) = read_frame(&mut r) {
        if let Ok(Some(msg)) = HolderReply::decode(frame.tag, &frame.body) {
            match msg {
                HolderReply::Output { offset, data, .. } => {
                    if stdout.write_all(&data).is_err() || stdout.flush().is_err() {
                        break;
                    }
                    let (tag, body) = HolderRequest::Ack { offset }.encode();
                    let _ = write_frame(&mut w, tag, 0, &body);
                }
                HolderReply::Event(SessionEvent::Exited { .. }) => break,
                _ => {}
            }
        }
    }
    Ok(())
}

fn cmd_report(host: Option<&str>, opts: RemoteOpts, args: Vec<String>) -> Result<(), String> {
    let mut session = std::env::var("TYTTYY_SESSION").ok();
    let mut state = None;
    let mut kind = None;
    let mut progress = None;
    let mut app = None;
    let mut title = None;
    let mut msg = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--session" => {
                i += 1;
                session = Some(args.get(i).ok_or("missing value for --session")?.clone());
            }
            "--state" => {
                i += 1;
                let s = args.get(i).ok_or("missing value for --state")?;
                state = Some(ProgramState::parse(s).ok_or_else(|| format!("invalid state '{s}'"))?);
            }
            "--kind" => {
                i += 1;
                let s = args.get(i).ok_or("missing value for --kind")?;
                kind = Some(BlockedKind::parse(s).ok_or_else(|| format!("invalid kind '{s}'"))?);
            }
            "--progress" => {
                i += 1;
                progress = Some(
                    args.get(i)
                        .ok_or("missing value for --progress")?
                        .parse::<u8>()
                        .map_err(|_| "invalid --progress")?,
                );
            }
            "--app" => {
                i += 1;
                app = Some(args.get(i).ok_or("missing value for --app")?.clone());
            }
            "--title" => {
                i += 1;
                title = Some(args.get(i).ok_or("missing value for --title")?.clone());
            }
            "--msg" => {
                i += 1;
                msg = Some(args.get(i).ok_or("missing value for --msg")?.clone());
            }
            other => return Err(format!("unknown flag '{other}'")),
        }
        i += 1;
    }

    let raw_session = session.ok_or("missing --session (and TYTTYY_SESSION is unset)")?;
    let state = state.ok_or("missing --state")?;
    let report = ProgramStatusReport::new(
        None,
        state,
        kind,
        progress,
        app.as_deref(),
        title.as_deref(),
        msg.as_deref(),
    )
    .map_err(str::to_owned)?;

    let (eff_host, session_target) = resolve_host_and_target(host, &raw_session);
    if let Some(h) = eff_host {
        let remote = RemoteFront::connect(&h, opts.allow_udp, opts.verbose)?;
        return match remote.call(ClientRequest::Report {
            session: session_target,
            report,
        })? {
            ClientReply::Ok => Ok(()),
            ClientReply::Failed(msg) => Err(msg),
            _ => Err("unexpected report reply".into()),
        };
    }

    let dir = paths::state_dir().map_err(|e| e.to_string())?;
    let (_, path) = front::resolve_session_socket(&dir, &session_target)?;
    match front::call_holder(&path, HolderRequest::Report { report }).map_err(|e| e.to_string())? {
        HolderReply::Ok => Ok(()),
        HolderReply::Failed(msg) => Err(msg),
        _ => Err("unexpected report reply".into()),
    }
}

fn cmd_adopt(host: Option<&str>, args: Vec<String>) -> Result<(), String> {
    if host.is_some() {
        return Err("adopt only supports local sessions".into());
    }
    let mut socket_fd: Option<RawFd> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--socket-fd" => {
                i += 1;
                socket_fd = Some(
                    args.get(i)
                        .ok_or("missing value for --socket-fd")?
                        .parse()
                        .map_err(|_| "invalid --socket-fd")?,
                );
            }
            other => return Err(format!("unknown flag '{other}'")),
        }
        i += 1;
    }
    let fd = socket_fd.ok_or("missing --socket-fd")?;
    if fd <= 2 {
        return Err(format!("invalid --socket-fd {fd}"));
    }
    let stream = unsafe { UnixStream::from_raw_fd(fd) };
    let (frame, maybe_fd) = recv_frame_with_fd(&stream)
        .map_err(|e| e.to_string())?
        .ok_or("closed before adopt request")?;
    let reply = match AdoptRequest::decode(frame.tag, &frame.body) {
        Ok(req) => match maybe_fd {
            Some(master_fd) => match paths::state_dir()
                .and_then(|dir| holder::spawn_adopted_holder_process(&dir, &req, master_fd))
            {
                Ok(session_id) => AdoptReply::Adopted { session_id },
                Err(err) => AdoptReply::Failed(err.to_string()),
            },
            None => AdoptReply::Failed("adopt request missing PTY master fd".into()),
        },
        Err(err) => AdoptReply::Failed(err.to_string()),
    };
    let (tag, body) = reply.encode();
    send_frame_with_fd(&stream, tag, frame.req_id, &body, None).map_err(|e| e.to_string())?;
    match reply {
        AdoptReply::Adopted { .. } => Ok(()),
        AdoptReply::Failed(msg) => Err(msg),
    }
}

fn cmd_handoff(host: Option<&str>, args: Vec<String>) -> Result<(), String> {
    if host.is_some() {
        return Err("handoff only supports local sessions".into());
    }
    let mut socket_fd: Option<RawFd> = None;
    let mut target: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--socket-fd" => {
                i += 1;
                socket_fd = Some(
                    args.get(i)
                        .ok_or("missing value for --socket-fd")?
                        .parse()
                        .map_err(|_| "invalid --socket-fd")?,
                );
            }
            other if !other.starts_with('-') && target.is_none() => {
                target = Some(other.to_owned());
            }
            other => return Err(format!("unexpected argument '{other}'")),
        }
        i += 1;
    }
    let fd = socket_fd.ok_or("missing --socket-fd")?;
    if fd <= 2 {
        return Err(format!("invalid --socket-fd {fd}"));
    }
    let target = target.ok_or("missing session id or name")?;
    let stream = unsafe { UnixStream::from_raw_fd(fd) };
    let res = paths::state_dir()
        .map_err(|e| e.to_string())
        .and_then(|dir| front::resolve_session_socket(&dir, &target))
        .and_then(|(_, sock)| holder::handoff_holder_socket(&sock).map_err(|e| e.to_string()));
    match res {
        Ok((reply, master)) => {
            let (tag, body) = reply.encode();
            send_frame_with_fd(&stream, tag, 1, &body, Some(master.as_fd()))
                .map_err(|e| e.to_string())?;
            Ok(())
        }
        Err(msg) => {
            let (tag, body) = HolderReply::Failed(msg.clone()).encode();
            let _ = send_frame_with_fd(&stream, tag, 1, &body, None);
            Err(msg)
        }
    }
}

fn wait_req_reply(r: &mut BufReader<impl Read>, req_id: u64) -> Result<HolderReply, String> {
    loop {
        let frame = read_frame(r)
            .map_err(|e| e.to_string())?
            .ok_or("holder closed connection")?;
        if frame.req_id != req_id {
            continue;
        }
        if let Some(reply) =
            HolderReply::decode(frame.tag, &frame.body).map_err(|e| e.to_string())?
        {
            return Ok(reply);
        }
    }
}

fn parse_signal(s: &str) -> Result<i32, String> {
    if let Ok(num) = s.parse::<i32>() {
        return Ok(num);
    }
    let upper = s.trim_start_matches("SIG").to_ascii_uppercase();
    match upper.as_str() {
        "HUP" => Ok(libc::SIGHUP),
        "INT" => Ok(libc::SIGINT),
        "QUIT" => Ok(libc::SIGQUIT),
        "KILL" => Ok(libc::SIGKILL),
        "TERM" => Ok(libc::SIGTERM),
        "USR1" => Ok(libc::SIGUSR1),
        "USR2" => Ok(libc::SIGUSR2),
        _ => Err(format!("unknown signal '{s}'")),
    }
}

fn current_tty_size() -> Option<PtySize> {
    let stdout = io::stdout();
    let ws = termios::tcgetwinsize(stdout.as_fd()).ok()?;
    Some(PtySize {
        rows: ws.ws_row.max(1),
        cols: ws.ws_col.max(1),
        pixel_width: ws.ws_xpixel,
        pixel_height: ws.ws_ypixel,
    })
}

struct RawModeGuard {
    orig: Option<Termios>,
}

impl RawModeGuard {
    fn enter() -> Self {
        let stdin = io::stdin();
        let Ok(mut attrs) = termios::tcgetattr(stdin.as_fd()) else {
            return Self { orig: None };
        };
        let orig = attrs.clone();
        attrs.make_raw();
        attrs.local_modes &= !LocalModes::ECHO;
        let _ = termios::tcsetattr(stdin.as_fd(), OptionalActions::Now, &attrs);
        Self { orig: Some(orig) }
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        if let Some(orig) = &self.orig {
            let stdin = io::stdin();
            let _ = termios::tcsetattr(stdin.as_fd(), OptionalActions::Now, orig);
        }
    }
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn sessions_to_json(sessions: &[SessionSummary]) -> String {
    let mut out = String::from("[");
    for (idx, s) in sessions.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        let name = s
            .name
            .as_deref()
            .map(json_escape)
            .unwrap_or_else(|| "null".into());
        let cwd = s
            .cwd
            .as_deref()
            .map(json_escape)
            .unwrap_or_else(|| "null".into());
        let fg = s
            .foreground_process
            .as_deref()
            .map(json_escape)
            .unwrap_or_else(|| "null".into());
        let status = s
            .status
            .as_ref()
            .map(|r| json_escape(r.state.as_str()))
            .unwrap_or_else(|| "null".into());
        let state = match s.state {
            SessionLifecycle::Running => "\"running\"".to_owned(),
            SessionLifecycle::Exited(_) => "\"exited\"".to_owned(),
        };
        let cmd: Vec<String> = s.command.iter().map(|c| json_escape(c)).collect();
        out.push_str(&format!(
            "{{\"id\":{},\"name\":{name},\"command\":[{}],\"cwd\":{cwd},\"rows\":{},\"cols\":{},\"state\":{state},\"has_writer\":{},\"viewer_count\":{},\"status\":{status},\"offset\":{},\"title\":{},\"foreground_process\":{fg},\"echo_enabled\":{}}}",
            json_escape(&s.id),
            cmd.join(","),
            s.size.rows,
            s.size.cols,
            s.has_writer,
            s.viewer_count,
            s.offset,
            json_escape(&s.title),
            s.echo_enabled,
        ));
    }
    out.push(']');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|v| (*v).to_owned()).collect()
    }

    #[test]
    fn parse_invocation_positional_host_and_flags() {
        let p = parse_invocation(s(&["localhost", "list"]))
            .unwrap()
            .unwrap();
        assert_eq!(p.host, None);
        assert_eq!(p.cmd, "list");

        let p = parse_invocation(s(&["user@server", "attach", "dev"]))
            .unwrap()
            .unwrap();
        assert_eq!(p.host.as_deref(), Some("user@server"));
        assert_eq!(p.cmd, "attach");
        assert_eq!(p.args, s(&["dev"]));

        let p = parse_invocation(s(&[
            "-v",
            "--no-udp",
            "user@server",
            "spawn",
            "--name",
            "x",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(p.host.as_deref(), Some("user@server"));
        assert_eq!(p.cmd, "spawn");
        assert!(p.verbose);
        assert!(!p.allow_udp);

        let p = parse_invocation(s(&["list"])).unwrap().unwrap();
        assert_eq!(p.host, None);
        assert_eq!(p.cmd, "list");

        assert!(parse_invocation(s(&["user@server"])).is_err());
        assert!(parse_invocation(s(&["user@server", "bogus"])).is_err());
    }

    #[test]
    fn split_host_target_shorthand() {
        assert_eq!(
            split_host_target("user@server/dev"),
            (Some("user@server".into()), "dev".into())
        );
        assert_eq!(split_host_target("localhost/dev"), (None, "dev".into()));
        assert_eq!(split_host_target("local/dev"), (None, "dev".into()));
        assert_eq!(split_host_target("dev"), (None, "dev".into()));
    }

    #[test]
    fn parse_detach_keys_variants() {
        assert_eq!(
            parse_detach_keys("ctrl-p,ctrl-q").unwrap(),
            vec![0x10, 0x11]
        );
        assert_eq!(
            parse_detach_keys("CTRL-P, CTRL-Q").unwrap(),
            vec![0x10, 0x11]
        );
        assert_eq!(parse_detach_keys("ctrl-]").unwrap(), vec![0x1d]);
        assert_eq!(parse_detach_keys("ctrl-\\").unwrap(), vec![0x1c]);
        assert_eq!(parse_detach_keys("ctrl-a,d").unwrap(), vec![0x01, b'd']);
        assert_eq!(parse_detach_keys("none").unwrap(), Vec::<u8>::new());
        assert!(parse_detach_keys("ctrl-nope").is_err());
    }

    #[test]
    fn detach_filter_ctrl_p_ctrl_q_same_and_split_reads() {
        let t0 = Instant::now();
        let mut f = DetachFilter::new(vec![0x10, 0x11]);
        assert_eq!(f.feed(b"hi\x10\x11", t0), (b"hi".to_vec(), true));

        assert_eq!(f.feed(&[0x10], t0), (vec![], false));
        assert_eq!(
            f.feed(&[0x11], t0 + Duration::from_millis(100)),
            (vec![], true)
        );
    }

    #[test]
    fn detach_filter_non_matching_second_key_flushes_ctrl_p() {
        let t0 = Instant::now();
        let mut f = DetachFilter::new(vec![0x10, 0x11]);
        assert_eq!(f.feed(&[0x10], t0), (vec![], false));
        assert_eq!(f.feed(b"x", t0), (vec![0x10, b'x'], false));
    }

    #[test]
    fn detach_filter_repeated_ctrl_p_then_ctrl_q() {
        let t0 = Instant::now();
        let mut f = DetachFilter::new(vec![0x10, 0x11]);
        assert_eq!(f.feed(&[0x10], t0), (vec![], false));
        assert_eq!(f.feed(&[0x10], t0), (vec![0x10], false));
        assert_eq!(f.feed(&[0x11], t0), (vec![], true));
    }

    #[test]
    fn detach_filter_flushes_lone_ctrl_p_after_timeout() {
        let t0 = Instant::now();
        let mut f = DetachFilter::new(vec![0x10, 0x11]);
        assert_eq!(f.feed(&[0x10], t0), (vec![], false));
        assert_eq!(
            f.flush_expired(t0 + Duration::from_millis(500), DETACH_PREFIX_TIMEOUT),
            vec![]
        );
        assert_eq!(
            f.flush_expired(t0 + DETACH_PREFIX_TIMEOUT, DETACH_PREFIX_TIMEOUT),
            vec![0x10]
        );
    }
}
