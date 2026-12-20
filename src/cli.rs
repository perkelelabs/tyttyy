//! Command-line interface for the single `pyttyd` binary.

use std::io::{self, BufReader, BufWriter, Read, Write};
use std::os::fd::{AsFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use rustix::termios::{self, LocalModes, OptionalActions, Termios};

use crate::front;
use crate::holder::{self, HolderConfig};
use crate::osc::{BlockedKind, ProgramState, ProgramStatusReport};
use crate::paths;
use crate::proto::{
    HolderReply, HolderRequest, PtySize, Role, SessionEvent, SessionLifecycle, SessionSummary,
    read_frame, write_frame,
};

static SIGWINCH_FLAG: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_sigwinch(_: libc::c_int) {
    SIGWINCH_FLAG.store(true, Ordering::Relaxed);
}

pub fn run(args: Vec<String>) -> Result<(), String> {
    let mut iter = args.into_iter();
    let Some(cmd) = iter.next() else {
        print_usage();
        return Ok(());
    };
    let rest: Vec<String> = iter.collect();
    match cmd.as_str() {
        "__holder" => cmd_holder(rest),
        "serve" => cmd_serve(),
        "spawn" => cmd_spawn(rest),
        "list" | "ls" => cmd_list(rest),
        "attach" => cmd_attach(rest),
        "kill" => cmd_kill(rest),
        "forget" => cmd_forget(rest),
        "send" => cmd_send(rest),
        "wait" => cmd_wait(rest),
        "history" => cmd_history(rest),
        "tail" => cmd_tail(rest),
        "report" => cmd_report(rest),
        "-h" | "--help" | "help" => {
            print_usage();
            Ok(())
        }
        "-V" | "--version" | "version" => {
            println!("pyttyd {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        other => Err(format!(
            "unknown subcommand '{other}' (run `pyttyd --help`)"
        )),
    }
}

fn print_usage() {
    eprintln!(
        "\
pyttyd - persistent terminal session daemon

Usage:
  pyttyd spawn [--name NAME] [--cwd DIR] [--tag K=V]... [--rows N] [--cols N] [--attach|-a] [-- CMD [ARGS...]]
  pyttyd serve
  pyttyd list [--json]
  pyttyd attach <id-or-name> [--viewer|--readonly] [--detach-keys ctrl-p,ctrl-q|ctrl-]|none]
  pyttyd kill [--signal SIG] [--forget] <id-or-name>
  pyttyd forget <id-or-name>
  pyttyd send <id-or-name> [--enter] <text...>
  pyttyd wait <id-or-name> [--state done|idle|blocked|error|exited] [--timeout SECS]
  pyttyd history <id-or-name> [--vt]
  pyttyd tail <id-or-name> [--follow|-f] [--bytes N]
  pyttyd report [--session ID] --state <state> [--kind <kind>] [--progress N] [--app NAME] [--title TEXT] [--msg TEXT]"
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
    })
    .map_err(|e| e.to_string())
}

fn cmd_serve() -> Result<(), String> {
    let dir = paths::state_dir().map_err(|e| e.to_string())?;
    front::run_serve(dir).map_err(|e| e.to_string())
}

fn cmd_spawn(args: Vec<String>) -> Result<(), String> {
    let dir = paths::state_dir().map_err(|e| e.to_string())?;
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

fn cmd_list(args: Vec<String>) -> Result<(), String> {
    let dir = paths::state_dir().map_err(|e| e.to_string())?;
    let json = args.iter().any(|a| a == "--json");
    let sessions = front::list_sessions(&dir).map_err(|e| e.to_string())?;
    if json {
        println!("{}", sessions_to_json(&sessions));
        return Ok(());
    }
    if sessions.is_empty() {
        return Ok(());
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
    Ok(())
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
                // Find the longest proper prefix of `seq` that matches the tail of
                // `seq[..matched] + [b]` so overlapping inputs like `Ctrl+P, Ctrl+P, Ctrl+Q`
                // forward only the extra `Ctrl+P` and still detach.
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

fn cmd_attach(args: Vec<String>) -> Result<(), String> {
    let dir = paths::state_dir().map_err(|e| e.to_string())?;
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

    let target = target.ok_or("usage: pyttyd attach <id-or-name>")?;
    attach_session(&dir, &target, role, force_writer, detach_keys)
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

fn cmd_kill(args: Vec<String>) -> Result<(), String> {
    let dir = paths::state_dir().map_err(|e| e.to_string())?;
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

    let target = target.ok_or("usage: pyttyd kill [--signal SIG] [--forget] <id-or-name>")?;
    let (_, path) = front::resolve_session_socket(&dir, &target)?;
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

fn cmd_forget(args: Vec<String>) -> Result<(), String> {
    let dir = paths::state_dir().map_err(|e| e.to_string())?;
    let target = args.first().ok_or("usage: pyttyd forget <id-or-name>")?;
    let (_, path) = front::resolve_session_socket(&dir, target)?;
    match front::call_holder(&path, HolderRequest::Forget).map_err(|e| e.to_string())? {
        HolderReply::Ok => Ok(()),
        HolderReply::Failed(msg) => Err(msg),
        _ => Err("unexpected forget reply".into()),
    }
}

fn cmd_send(args: Vec<String>) -> Result<(), String> {
    let dir = paths::state_dir().map_err(|e| e.to_string())?;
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
    let target = target.ok_or("usage: pyttyd send <id-or-name> [--enter] <text...>")?;
    let mut text = parts.join(" ");
    if enter {
        text.push('\r');
    }

    let (_, path) = front::resolve_session_socket(&dir, &target)?;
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

fn cmd_wait(args: Vec<String>) -> Result<(), String> {
    let dir = paths::state_dir().map_err(|e| e.to_string())?;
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

    let target = target.ok_or(
        "usage: pyttyd wait <id-or-name> [--state done|idle|blocked|error|exited] [--timeout SECS]",
    )?;
    let (_, path) = front::resolve_session_socket(&dir, &target)?;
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

fn cmd_history(args: Vec<String>) -> Result<(), String> {
    let dir = paths::state_dir().map_err(|e| e.to_string())?;
    let vt = args.iter().any(|a| a == "--vt");
    let target = args
        .iter()
        .find(|a| !a.starts_with('-'))
        .ok_or("usage: pyttyd history <id-or-name> [--vt]")?;
    let (_, path) = front::resolve_session_socket(&dir, target)?;
    match front::call_holder(&path, HolderRequest::History { vt }).map_err(|e| e.to_string())? {
        HolderReply::History(data) => {
            io::stdout().write_all(&data).map_err(|e| e.to_string())?;
            io::stdout().flush().map_err(|e| e.to_string())
        }
        HolderReply::Failed(msg) => Err(msg),
        _ => Err("unexpected history reply".into()),
    }
}

fn cmd_tail(args: Vec<String>) -> Result<(), String> {
    let dir = paths::state_dir().map_err(|e| e.to_string())?;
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
    let target = target.ok_or("usage: pyttyd tail <id-or-name> [--follow|-f] [--bytes N]")?;
    let (_, path) = front::resolve_session_socket(&dir, &target)?;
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

fn cmd_report(args: Vec<String>) -> Result<(), String> {
    let dir = paths::state_dir().map_err(|e| e.to_string())?;
    let mut session = std::env::var("PYTTYD_SESSION").ok();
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

    let session = session.ok_or("missing --session (and PYTTYD_SESSION is unset)")?;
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

    let (_, path) = front::resolve_session_socket(&dir, &session)?;
    match front::call_holder(&path, HolderRequest::Report { report }).map_err(|e| e.to_string())? {
        HolderReply::Ok => Ok(()),
        HolderReply::Failed(msg) => Err(msg),
        _ => Err("unexpected report reply".into()),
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
