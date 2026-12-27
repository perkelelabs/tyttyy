//! `tyttyy listen`: the sessions of this machine for the other devices of its user in the
//! tailnet. `tailscale serve` brings the connections with a PROXY protocol header, and Tailscale
//! tells whose device that is. Each connection that gets in has a `tyttyy serve` of its own.

use std::ffi::OsString;
use std::io::{self, Read};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
#[cfg(unix)]
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crate::devices::Devices;
use crate::paths;
use crate::tailscale::Tailscale;

pub const DEFAULT_PORT: u16 = 9092;
/// The port of `listen --admin`.
#[cfg(windows)]
pub const ADMIN_PORT: u16 = 9093;
/// How long a connection can take to say where it comes from.
const HEADER_WAIT: Duration = Duration::from_secs(5);
/// The header of `tailscale serve` has 28 or 52 bytes.
const MAX_HEADER: usize = 1024;
const MAX_UNKNOWN: usize = 32;
const MAX_CONNECTIONS: usize = 256;
const OWNER_WAIT: Duration = Duration::from_secs(3);
const SIGNATURE: &[u8; 12] = b"\r\n\r\n\0\r\nQUIT\n";

pub struct Config {
    pub port: u16,
    pub check_identity: bool,
    /// `None`: the user of this device.
    pub owner: Option<String>,
    /// The devices of the owner that get in: names or ids, and a file with more of them.
    pub devices: Vec<String>,
    pub devices_file: Option<PathBuf>,
    /// The socket of `tailscaled`; `None`: at its usual place.
    pub tailscaled: Option<PathBuf>,
    /// This is a container with a user namespace: `tailscaled` runs outside of it.
    pub trust_host: bool,
}

/// Set once, before the first connection.
static TRUST_HOST: AtomicBool = AtomicBool::new(false);

struct Guard {
    owner: String,
    user_id: Option<u64>,
    devices: Devices,
    tailscale: Tailscale,
}

/// `tyttyy listen`: reads its flags and serves.
pub fn run_from_args(args: Vec<String>) -> Result<(), String> {
    let mut config = Config {
        port: DEFAULT_PORT,
        check_identity: true,
        owner: None,
        devices: Vec::new(),
        devices_file: None,
        tailscaled: None,
        trust_host: false,
    };
    #[cfg(windows)]
    if args.first().is_some_and(|flag| flag == "--admin") {
        return admin::run_from_args(&args[1..]);
    }
    let mut args = args.into_iter();
    while let Some(flag) = args.next() {
        let mut value = || args.next().ok_or(format!("missing value for {flag}"));
        match flag.as_str() {
            "--port" => config.port = value()?.parse().map_err(|_| "invalid --port")?,
            "--owner" => config.owner = Some(value()?),
            "--device" => config.devices.push(value()?),
            "--devices" => config.devices_file = Some(value()?.into()),
            "--no-identity-check" => config.check_identity = false,
            "--trust-host" => config.trust_host = true,
            "--tailscaled" => config.tailscaled = Some(value()?.into()),
            other => return Err(format!("unknown flag '{other}'")),
        }
    }
    run(config).map_err(|e| e.to_string())
}

/// Serves until the process ends.
pub fn run(config: Config) -> io::Result<()> {
    // A connection through `tailscale serve`, which any program of the user can set up, must
    // not end in administrator rights. The tests run over SSH, which has them.
    #[cfg(windows)]
    if !cfg!(debug_assertions) && crate::elevated::is_elevated() {
        return Err(io::Error::other(
            "listen does not run with administrator rights: start it as an ordinary process",
        ));
    }
    TRUST_HOST.store(config.trust_host, Ordering::Relaxed);
    // A session lives longer than the listener. It must not keep the log of the listener
    // open: the next listener could not open it then.
    #[cfg(windows)]
    keep_std_handles();
    let guard = if config.check_identity {
        if !cfg!(any(target_os = "linux", target_os = "macos", windows)) {
            return Err(io::Error::other(
                "cannot verify the local proxy on this platform",
            ));
        }
        #[cfg(target_os = "macos")]
        eprintln!(
            "tyttyy: WARNING: macOS cannot distinguish connections from other local users. They can supply a false PROXY header. Use only on a trusted Mac."
        );
        if config
            .owner
            .as_deref()
            .is_some_and(|s| !crate::tailscale::valid_login(s))
        {
            return Err(io::Error::other("invalid --owner"));
        }
        let tailscale = Tailscale::new(config.tailscaled);
        let (user_id, owner) = wait_for_owner(&tailscale, config.owner)?;
        let devices = Devices::new(config.devices, config.devices_file, paths::devices_file());
        eprintln!("tyttyy: who gets in, of {owner}: {}", devices.describe());
        Some(Arc::new(Guard {
            owner,
            user_id,
            devices,
            tailscale,
        }))
    } else {
        if config.owner.is_some() || !config.devices.is_empty() || config.devices_file.is_some() {
            return Err(io::Error::other(
                "--no-identity-check cannot enforce owner or device restrictions",
            ));
        }
        eprintln!(
            "tyttyy: WARNING: --no-identity-check is for tests only. Anyone who can reach 127.0.0.1 gets in."
        );
        None
    };
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, config.port))?;
    eprintln!("tyttyy: listening on {}", listener.local_addr()?);
    let (unknown, total) = (Counter::default(), Counter::default());
    for stream in listener.incoming() {
        let stream = match stream {
            Ok(stream) => stream,
            Err(err) => {
                // Such as too many open files: the next one can work.
                eprintln!("tyttyy: {err}");
                thread::sleep(Duration::from_millis(100));
                continue;
            }
        };
        let deadline = Instant::now() + HEADER_WAIT;
        let Some((connection, ticket)) = reserve(&total, &unknown) else {
            continue;
        };
        let guard = guard.clone();
        let handle = move || {
            let _connection = connection;
            let admission = guard.as_ref().map(|guard| guard.admit(&stream, deadline));
            drop(ticket);
            let options = match admission {
                None => Vec::new(),
                Some(Ok(options)) => options,
                Some(Err(err)) => {
                    eprintln!("tyttyy: refused a connection: {err}");
                    return;
                }
            };
            if let Err(err) = serve(stream, options) {
                eprintln!("tyttyy: {err}");
            }
        };
        if let Err(err) = thread::Builder::new().spawn(handle) {
            eprintln!("tyttyy: {err}");
        }
    }
    Ok(())
}

/// No program that starts from here gets the standard handles by accident.
#[cfg(windows)]
fn keep_std_handles() {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
    for handle in [
        io::stdin().as_raw_handle(),
        io::stdout().as_raw_handle(),
        io::stderr().as_raw_handle(),
    ] {
        // SAFETY: a handle of this process; a missing one only makes the call fail.
        unsafe { SetHandleInformation(handle.cast(), HANDLE_FLAG_INHERIT, 0) };
    }
}

/// The owner is the user of this device. `tailscaled` can start later than this program.
fn wait_for_owner(
    tailscale: &Tailscale,
    configured: Option<String>,
) -> io::Result<(Option<u64>, String)> {
    let mut told = false;
    loop {
        match tailscale.own_login(Tailscale::deadline()) {
            Ok(Some((id, login))) => {
                if configured
                    .as_ref()
                    .is_some_and(|name| !name.eq_ignore_ascii_case(&login))
                {
                    return Err(io::Error::other("--owner does not match the local user"));
                }
                return Ok((Some(id), login));
            }
            Ok(None) => {
                if let Some(owner) = configured {
                    return Ok((None, owner));
                }
                return Err(io::Error::other(
                    "this device has tags and no user: say who with --owner <login>",
                ));
            }
            Err(err) if !told => {
                eprintln!("tyttyy: waiting for Tailscale: {err}");
                told = true;
            }
            Err(_) => {}
        }
        thread::sleep(OWNER_WAIT);
    }
}

#[derive(Clone, Default)]
struct Counter(Arc<AtomicUsize>);

struct Ticket(Counter);

impl Counter {
    fn enter(&self, most: usize) -> Option<Ticket> {
        self.0
            .try_update(Ordering::AcqRel, Ordering::Relaxed, |n| {
                (n < most).then(|| n + 1)
            })
            .ok()?;
        Some(Ticket(self.clone()))
    }
}

fn reserve(total: &Counter, unknown: &Counter) -> Option<(Ticket, Ticket)> {
    Some((total.enter(MAX_CONNECTIONS)?, unknown.enter(MAX_UNKNOWN)?))
}

impl Drop for Ticket {
    fn drop(&mut self) {
        self.0.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Guard {
    fn admit(&self, stream: &TcpStream, deadline: Instant) -> io::Result<Vec<OsString>> {
        // Check before waiting for a header so an untrusted local user cannot
        // hold admission slots for the full header timeout by staying silent.
        let sender = check_sender(stream, deadline)?;
        let address = read_header(&mut Deadline(stream, deadline))?;
        let deadline = Tailscale::deadline();
        let device = self.tailscale.who_is(address, deadline)?;
        let owner = self.tailscale.own_login(deadline)?;
        if owner != self.user_id.map(|id| (id, self.owner.clone())) {
            return Err(io::Error::other("the local owner changed"));
        }
        let checked = match &device.login {
            Some(login)
                if login.eq_ignore_ascii_case(&self.owner)
                    && self.user_id.is_none_or(|id| id == device.user_id) =>
            {
                self.devices.check(&device)
            }
            Some(_) => Err(io::Error::other("it is of another user")),
            None => Err(io::Error::other("it has no user")),
        };
        // The user can copy the name or the id to the list.
        checked.map_err(|why| {
            let name = device.name.trim_end_matches('.');
            io::Error::other(format!("{name} (id {}, {address}): {why}", device.id))
        })?;
        // A FIN can be behind buffered client requests.
        if check_sender(stream, deadline)? != sender || Instant::now() >= deadline {
            return Err(io::Error::other("sender changed or admission expired"));
        }
        let mut options = self.devices.options();
        options.extend([
            OsString::from("--peer-name"),
            device.name.into(),
            "--peer-id".into(),
            device.id.into(),
        ]);
        Ok(options)
    }
}

#[cfg(unix)]
pub(crate) fn trusted_uid(uid: u32) -> io::Result<()> {
    trusted(uid, TRUST_HOST.load(Ordering::Relaxed))
}

#[cfg(unix)]
fn trusted(uid: u32, _host: bool) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        // Unmapped users can all appear under the same configurable UID.
        let overflow = std::fs::read_to_string("/proc/sys/kernel/overflowuid")?;
        if overflow
            .trim()
            .parse::<u32>()
            .ok()
            .is_none_or(|value| value == uid)
        {
            return match _host {
                true => Ok(()),
                false => Err(io::Error::other(
                    "the local user is not known here: in a container, see --trust-host",
                )),
            };
        }
    }
    if uid == 0 || uid == rustix::process::geteuid().as_raw() {
        Ok(())
    } else {
        Err(io::Error::other(format!("untrusted local user {uid}")))
    }
}

/// The connection has to come from the Tailscale service, which runs as SYSTEM: any other
/// program could say in the header that it is any device. Gives its process id.
#[cfg(windows)]
fn check_sender(stream: &TcpStream, _: Instant) -> io::Result<u64> {
    let pid = windows::sender(stream.peer_addr()?, stream.local_addr()?)?;
    windows::check_is_tailscale(pid)?;
    Ok(u64::from(pid))
}

#[cfg(windows)]
mod admin;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "macos")]
fn check_sender(stream: &TcpStream, _: Instant) -> io::Result<u64> {
    use std::os::fd::{AsRawFd, FromRawFd};

    if !stream.peer_addr()?.ip().is_loopback() {
        return Err(io::Error::other("expected a local proxy"));
    }
    // EV_EOF reports a FIN even when client requests remain in the receive buffer.
    // SAFETY: kqueue returns a new descriptor on success.
    let fd = unsafe { libc::kqueue() };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let queue = unsafe { OwnedFd::from_raw_fd(fd) };
    let change = libc::kevent {
        ident: stream.as_raw_fd() as _,
        filter: libc::EVFILT_READ,
        flags: libc::EV_ADD,
        fflags: 0,
        data: 0,
        udata: std::ptr::null_mut(),
    };
    let mut event = change;
    let now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: both descriptors and the single input and output entries live through the call.
    let n = unsafe { libc::kevent(queue.as_raw_fd(), &change, 1, &mut event, 1, &now) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    if n != 0 && event.flags & (libc::EV_EOF | libc::EV_ERROR) != 0 {
        return Err(io::Error::other("the proxy disconnected"));
    }
    // Darwin does not expose the local TCP sender's UID or socket inode here.
    Ok(0)
}

#[cfg(target_os = "linux")]
fn check_sender(stream: &TcpStream, deadline: Instant) -> io::Result<(u32, u64)> {
    use std::io::BufReader;
    use std::os::fd::AsRawFd;
    let (uid, inode) = sender_of(
        || std::fs::File::open("/proc/self/net/tcp").map(BufReader::new),
        stream.peer_addr()?,
        stream.local_addr()?,
        deadline,
    )?;
    trusted_uid(uid)?;
    let mut fd = libc::pollfd {
        fd: stream.as_raw_fd(),
        events: libc::POLLRDHUP,
        revents: 0,
    };
    // SAFETY: fd lives for this poll of one entry.
    if unsafe { libc::poll(&mut fd, 1, 0) } != 0 {
        return Err(io::Error::other("the proxy disconnected"));
    }
    Ok((uid, inode))
}

#[cfg(target_os = "linux")]
fn sender_of<R: io::BufRead>(
    mut open: impl FnMut() -> io::Result<R>,
    peer: SocketAddr,
    own: SocketAddr,
    deadline: Instant,
) -> io::Result<(u32, u64)> {
    let bad = || io::Error::other("no unique established proxy socket");
    let written = |address: SocketAddr| {
        let SocketAddr::V4(address) = address else {
            return Err(bad());
        };
        if !address.ip().is_loopback() {
            return Err(bad());
        }
        let ip = u32::from_ne_bytes(address.ip().octets());
        Ok(format!("{ip:08X}:{:04X}", address.port()))
    };
    let (peer, own) = (written(peer)?, written(own)?);
    // /proc resumes a walk in a changing table. A row can be skipped or
    // repeated. Require one clean pass and agreement across all observations.
    // Bound the work even when the reverse socket really is absent.
    let mut observed = None;
    let mut line = String::new();
    for _ in 0..3 {
        if Instant::now() >= deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let mut table = open()?;
        let mut matches = 0;
        loop {
            line.clear();
            let n = table.read_line(&mut line)?;
            if Instant::now() >= deadline {
                return Err(io::ErrorKind::TimedOut.into());
            }
            if n == 0 {
                break;
            }
            let mut fields = line.split_ascii_whitespace().skip(1);
            if fields.next() != Some(peer.as_str()) || fields.next() != Some(own.as_str()) {
                continue;
            }
            // TIME_WAIT can report UID zero. Require a live reverse socket.
            if fields.next() != Some("01") {
                return Err(bad());
            }
            let uid = fields.nth(3).and_then(|v| v.parse().ok()).ok_or_else(bad)?;
            let inode = fields.nth(1).and_then(|v| v.parse().ok()).ok_or_else(bad)?;
            if inode == 0 || observed.is_some_and(|id| id != (uid, inode)) {
                return Err(bad());
            }
            observed = Some((uid, inode));
            matches += 1;
        }
        if matches == 1 {
            return observed.ok_or_else(bad);
        }
    }
    Err(bad())
}

/// Reads until a moment, however slowly the bytes come.
struct Deadline<'a>(&'a TcpStream, Instant);

impl Read for Deadline<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = self.1.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        self.0.set_read_timeout(Some(left))?;
        let n = (&mut &*self.0).read(buf)?;
        if Instant::now() >= self.1 {
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok(n)
    }
}

/// Reads a PROXY protocol v2 header, and nothing after it: the address of the other device.
fn read_header(from: &mut impl Read) -> io::Result<SocketAddr> {
    let bad = |why: &str| io::Error::new(io::ErrorKind::InvalidData, why.to_owned());
    let mut start = [0; 16];
    from.read_exact(&mut start)?;
    if &start[..12] != SIGNATURE {
        return Err(bad("no PROXY protocol header"));
    }
    let len = usize::from(u16::from_be_bytes([start[14], start[15]]));
    if len > MAX_HEADER {
        return Err(bad("the header is too long"));
    }
    let fixed = match (start[12], start[13]) {
        (0x21, 0x11) if len >= 12 => 12,
        (0x21, 0x21) if len >= 36 => 36,
        _ => return Err(bad("no TCP address in the header")),
    };
    let mut rest = vec![0; len];
    from.read_exact(&mut rest)?;
    let port = |at: usize| u16::from_be_bytes([rest[at], rest[at + 1]]);
    let mut tlvs = &rest[fixed..];
    while !tlvs.is_empty() {
        let [_, hi, lo, data @ ..] = tlvs else {
            return Err(bad("short PROXY extension"));
        };
        let size = usize::from(u16::from_be_bytes([*hi, *lo]));
        tlvs = data
            .get(size..)
            .ok_or_else(|| bad("short PROXY extension"))?;
    }
    let source = if fixed == 12 {
        let ip: [u8; 4] = rest[..4].try_into().unwrap();
        SocketAddr::from((Ipv4Addr::from(ip), port(8)))
    } else {
        let ip: [u8; 16] = rest[..16].try_into().unwrap();
        SocketAddr::new(Ipv6Addr::from(ip).to_canonical(), port(32))
    };
    if source.port() == 0
        || source.ip().is_unspecified()
        || source.ip().is_loopback()
        || source.ip().is_multicast()
    {
        return Err(bad("invalid proxy source"));
    }
    Ok(source)
}

/// Runs `tyttyy serve` for the connection until it ends. A process of its own, as for each
/// client: a failure ends one connection, an update of the program counts for the next one, and
/// a restart of this listener ends none.
#[cfg(unix)]
fn serve(stream: TcpStream, options: Vec<OsString>) -> io::Result<()> {
    stream.set_read_timeout(None)?;
    stream.set_nodelay(true)?;
    let input = OwnedFd::from(stream.try_clone()?);
    let mut child = Command::new(paths::own_exe()?)
        .args(["serve", "--socket"])
        .args(options)
        .stdin(input)
        .stdout(OwnedFd::from(stream))
        .spawn()?;
    child.wait().map(drop)
}

/// As on Unix a process for each connection, but a socket cannot be its stdin here: the
/// bytes go through this process.
#[cfg(windows)]
fn serve(stream: TcpStream, options: Vec<OsString>) -> io::Result<()> {
    use std::net::Shutdown;
    use std::os::windows::process::CommandExt;
    use std::process::Stdio;
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

    stream.set_read_timeout(None)?;
    stream.set_nodelay(true)?;
    stream.set_write_timeout(Some(Duration::from_secs(60)))?;
    let mut input = stream.try_clone()?;
    let mut output = stream;
    let mut command = Command::new(paths::own_exe()?);
    command.args(["serve", "--relayed"]).args(options);
    // The user can set these for every program, also for one with administrator rights,
    // and they make .NET or PowerShell load code.
    if crate::elevated::is_elevated() {
        for (key, _) in std::env::vars_os() {
            let name = key.to_string_lossy().to_ascii_uppercase();
            if ["COR_", "CORECLR_", "DOTNET_", "PSMODULEPATH"]
                .iter()
                .any(|start| name.starts_with(start))
            {
                command.env_remove(key);
            }
        }
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()?;
    let (Some(mut to_child), Some(mut from_child)) = (child.stdin.take(), child.stdout.take())
    else {
        return Err(io::Error::other("no pipes to serve"));
    };
    let up = thread::Builder::new().spawn(move || {
        let _ = io::copy(&mut input, &mut to_child);
    })?;
    let _ = io::copy(&mut from_child, &mut output);
    // Ends the thread above, which drops the stdin of the child.
    let _ = output.shutdown(Shutdown::Both);
    let _ = up.join();
    child.wait().map(drop)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn header(command: u8, family: u8, body: &[u8]) -> Vec<u8> {
        let mut out = SIGNATURE.to_vec();
        out.extend([command, family]);
        out.extend((body.len() as u16).to_be_bytes());
        out.extend(body);
        out
    }

    #[test]
    fn pending_admissions_count_toward_both_limits() {
        let (total, unknown) = (Counter::default(), Counter::default());
        let admitted: Vec<_> = (0..MAX_CONNECTIONS - MAX_UNKNOWN)
            .map(|_| reserve(&total, &unknown).unwrap().0)
            .collect();
        let pending: Vec<_> = (0..MAX_UNKNOWN)
            .map(|_| reserve(&total, &unknown).unwrap())
            .collect();
        assert!(reserve(&total, &unknown).is_none());
        assert_eq!(total.0.load(Ordering::Relaxed), MAX_CONNECTIONS);
        drop(admitted);
        assert!(reserve(&total, &unknown).is_none());
        drop(pending);
        assert_eq!(total.0.load(Ordering::Relaxed), 0);
        assert_eq!(unknown.0.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn the_header_names_the_other_device() {
        let v4 = [100, 64, 0, 7, 100, 64, 0, 1, 0x30, 0x39, 0x23, 0x84];
        let mut bytes = header(0x21, 0x11, &v4);
        bytes.extend(b"rest");
        let mut from = &bytes[..];
        let address = read_header(&mut from).unwrap();
        assert_eq!(address, "100.64.0.7:12345".parse().unwrap());
        assert_eq!(from, b"rest", "what follows is for the protocol");

        let ip: Ipv6Addr = "fd7a::7".parse().unwrap();
        let mut v6 = ip.octets().to_vec();
        v6.extend([0; 16]);
        v6.extend([0x30, 0x39, 0x23, 0x84]);
        // An extension after the addresses.
        v6.extend([0x04, 0, 1, 0]);
        let address = read_header(&mut &header(0x21, 0x21, &v6)[..]).unwrap();
        assert_eq!(address, "[fd7a::7]:12345".parse().unwrap());
    }

    #[test]
    fn a_strange_header_is_refused() {
        let v4 = [1; 12];
        let cases = [
            header(0x21, 0x11, &[1; 13]),
            header(0x21, 0x11, &[1; 15]),
            header(0x21, 0x11, &[0; 12]),
            header(0x20, 0x11, &v4),
            header(0x20, 0x00, &[]),
            header(0x11, 0x11, &v4),
            header(0x21, 0x12, &v4),
            header(0x21, 0x11, &v4[..11]),
            header(0x21, 0x21, &v4),
            header(0x21, 0x11, &[0; MAX_HEADER + 1]),
            header(0x21, 0x11, &v4)[..20].to_vec(),
            b"PROXY TCP4 100.64.0.7 100.64.0.1 1 2\r\n".to_vec(),
        ];
        for bytes in cases {
            assert!(read_header(&mut &bytes[..]).is_err(), "{bytes:?}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn stale_or_ambiguous_proxy_is_not_root() {
        let peer = "127.0.0.1:1".parse().unwrap();
        let own = "127.0.0.1:2".parse().unwrap();
        let ip = u32::from_ne_bytes(Ipv4Addr::LOCALHOST.octets());
        let row = format!("1: {ip:08X}:0001 {ip:08X}:0002 01 a b c 0 0 123\n");
        let lookup = |table: &str| {
            sender_of(
                || Ok(table.as_bytes()),
                peer,
                own,
                Instant::now() + HEADER_WAIT,
            )
        };
        assert_eq!(lookup(&row).unwrap(), (0, 123));
        for bad in [
            String::new(),
            row.replace(" 01 ", " 06 "),
            row.replace("123", "0"),
            row.repeat(2),
        ] {
            assert!(lookup(&bad).is_err());
        }
        let overflow = std::fs::read_to_string("/proc/sys/kernel/overflowuid").unwrap();
        let overflow = overflow.trim().parse().unwrap();
        assert!(trusted(overflow, false).is_err());
        assert!(trusted(overflow, true).is_ok());
        assert!(trusted(overflow - 1, true).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_changing_table_needs_a_clean_pass_with_the_same_sender() {
        let peer = "127.0.0.1:1".parse().unwrap();
        let own = "127.0.0.1:2".parse().unwrap();
        let ip = u32::from_ne_bytes(Ipv4Addr::LOCALHOST.octets());
        let row = format!("1: {ip:08X}:0001 {ip:08X}:0002 01 a b c 42 0 123\n");
        let repeated = row.repeat(2);
        let lookup = |passes: &[&str]| {
            let mut passes = passes.iter();
            sender_of(
                || Ok(passes.next().unwrap().as_bytes()),
                peer,
                own,
                Instant::now() + HEADER_WAIT,
            )
        };
        assert_eq!(lookup(&["", &repeated, &row]).unwrap(), (42, 123));
        assert!(lookup(&[&repeated, &row.replace("123", "456")]).is_err());
        assert!(lookup(&[&repeated, &row.replace("42", "43")]).is_err());
        assert!(lookup(&[&format!("{row}{}", row.replace("123", "456"))]).is_err());
        assert!(lookup(&[&row.replace(" 01 ", " 06 ")]).is_err());
        assert!(sender_of(|| Ok(row.as_bytes()), peer, own, Instant::now()).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_sender_is_known() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (stream, peer) = listener.accept().unwrap();
        let deadline = Instant::now() + HEADER_WAIT;
        let uid = rustix::process::geteuid().as_raw();
        let sender = check_sender(&stream, deadline).unwrap();
        assert_eq!(sender.0, uid);
        assert_eq!(check_sender(&stream, deadline).unwrap(), sender);
        let other = SocketAddr::new("127.0.0.2".parse().unwrap(), peer.port());
        let own = stream.local_addr().unwrap();
        let open = || std::fs::File::open("/proc/self/net/tcp").map(io::BufReader::new);
        assert!(sender_of(open, other, own, deadline).is_err());
        drop(client);
    }
}
