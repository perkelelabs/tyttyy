//! `tyttyy listen`: the sessions of this machine for the other devices of its user in the
//! tailnet. `tailscale serve` brings the connections with a PROXY protocol header, and Tailscale
//! tells whose device that is. Each connection that gets in has a `tyttyy serve` of its own.

use std::io::{self, Read};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crate::devices::Devices;
use crate::paths;
use crate::tailscale::Tailscale;

pub const DEFAULT_PORT: u16 = 9092;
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
    /// `None`: the user of this device.
    pub owner: Option<String>,
    /// The devices of the owner that get in: names or ids, and a file with more of them.
    pub devices: Vec<String>,
    pub devices_file: Option<PathBuf>,
    /// The socket of `tailscaled`; `None`: at its usual place.
    pub tailscaled: Option<PathBuf>,
}

struct Guard {
    owner: String,
    user_id: Option<u64>,
    devices: Devices,
    tailscale: Tailscale,
}

/// Serves until the process ends.
pub fn run(config: Config) -> io::Result<()> {
    if !cfg!(target_os = "linux") {
        return Err(io::Error::other("cannot verify the local proxy on this platform"));
    }
    let tailscale = Tailscale::new(config.tailscaled);
    if config.owner.as_deref().is_some_and(|s| !crate::tailscale::valid_login(s)) {
        return Err(io::Error::other("invalid --owner"));
    }
    let (user_id, owner) = wait_for_owner(&tailscale, config.owner)?;
    let devices = Devices::new(config.devices, config.devices_file, paths::devices_file());
    eprintln!("tyttyy: who gets in, of {owner}: {}", devices.describe());
    let guard = Arc::new(Guard { owner, user_id, devices, tailscale });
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
            if let Err(err) = guard.admit(&stream, deadline) {
                eprintln!("tyttyy: refused a connection: {err}");
                return;
            }
            drop(ticket);
            if let Err(err) = serve(stream) {
                eprintln!("tyttyy: {err}");
            }
        };
        if let Err(err) = thread::Builder::new().spawn(handle) {
            eprintln!("tyttyy: {err}");
        }
    }
    Ok(())
}

/// The owner is the user of this device. `tailscaled` can start later than this program.
fn wait_for_owner(tailscale: &Tailscale, configured: Option<String>) -> io::Result<(Option<u64>, String)> {
    let mut told = false;
    loop {
        match tailscale.own_login(Tailscale::deadline()) {
            Ok(Some((id, login))) => {
                if configured.as_ref().is_some_and(|name| !name.eq_ignore_ascii_case(&login)) {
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
        let ticket = Ticket(self.clone());
        (self.0.fetch_add(1, Ordering::AcqRel) < most).then_some(ticket)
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
    fn admit(&self, stream: &TcpStream, deadline: Instant) -> io::Result<()> {
        let sender = check_sender(stream)?;
        let address = read_header(&mut Deadline(stream, deadline))?;
        let deadline = Tailscale::deadline();
        let device = self.tailscale.who_is(address, deadline)?;
        let owner = self.tailscale.own_login(deadline)?;
        if owner != self.user_id.map(|id| (id, self.owner.clone())) {
            return Err(io::Error::other("the local owner changed"));
        }
        let checked = match &device.login {
            Some(login) if login.eq_ignore_ascii_case(&self.owner)
                && self.user_id.is_none_or(|id| id == device.user_id) => self.devices.check(&device),
            Some(_) => Err(io::Error::other("it is of another user")),
            None => Err(io::Error::other("it has no user")),
        };
        // The user can copy the name or the id to the list.
        checked.map_err(|why| {
            let name = device.name.trim_end_matches('.');
            io::Error::other(format!("{name} (id {}, {address}): {why}", device.id))
        })?;
        // A FIN can be behind buffered client requests.
        if check_sender(stream)? != sender || Instant::now() >= deadline {
            return Err(io::Error::other("sender changed or admission expired"));
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn trusted_uid(uid: u32) -> io::Result<()> {
    if uid == 0 || (uid == rustix::process::geteuid().as_raw() && uid != 65534) {
        Ok(())
    } else {
        Err(io::Error::other(format!("untrusted local user {uid}")))
    }
}

#[cfg(not(target_os = "linux"))]
fn check_sender(_: &TcpStream) -> io::Result<u64> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(target_os = "linux")]
fn check_sender(stream: &TcpStream) -> io::Result<u64> {
    use std::io::BufReader;
    use std::os::fd::AsRawFd;
    let table = BufReader::new(std::fs::File::open("/proc/self/net/tcp")?);
    let (uid, inode) = sender_of(table, stream.peer_addr()?, stream.local_addr()?)?;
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
    Ok(inode)
}

#[cfg(target_os = "linux")]
fn sender_of(table: impl io::BufRead, peer: SocketAddr, own: SocketAddr) -> io::Result<(u32, u64)> {
    let bad = || io::Error::other("no unique established proxy socket");
    let written = |address: SocketAddr| {
        let SocketAddr::V4(address) = address else { return Err(bad()) };
        if !address.ip().is_loopback() {
            return Err(bad());
        }
        let ip = u32::from_ne_bytes(address.ip().octets());
        Ok(format!("{ip:08X}:{:04X}", address.port()))
    };
    let (peer, own) = (written(peer)?, written(own)?);
    let mut found = None;
    for line in table.lines() {
        let line = line?;
        let mut fields = line.split_whitespace().skip(1);
        if fields.next() != Some(peer.as_str()) || fields.next() != Some(own.as_str()) {
            continue;
        }
        // TIME_WAIT can report UID zero. Require a live reverse socket.
        if found.is_some() || fields.next() != Some("01") {
            return Err(bad());
        }
        let uid = fields.nth(3).and_then(|v| v.parse().ok()).ok_or_else(bad)?;
        let inode = fields.nth(1).and_then(|v| v.parse().ok()).ok_or_else(bad)?;
        if inode == 0 {
            return Err(bad());
        }
        found = Some((uid, inode));
    }
    found.ok_or_else(bad)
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
        tlvs = data.get(size..).ok_or_else(|| bad("short PROXY extension"))?;
    }
    let source = if fixed == 12 {
        let ip: [u8; 4] = rest[..4].try_into().unwrap();
        SocketAddr::from((Ipv4Addr::from(ip), port(8)))
    } else {
        let ip: [u8; 16] = rest[..16].try_into().unwrap();
        SocketAddr::new(Ipv6Addr::from(ip).to_canonical(), port(32))
    };
    if source.port() == 0 || source.ip().is_unspecified() || source.ip().is_loopback()
        || source.ip().is_multicast()
    {
        return Err(bad("invalid proxy source"));
    }
    Ok(source)
}

/// Runs `tyttyy serve` for the connection until it ends. A process of its own, as for each
/// client: a failure ends one connection, an update of the program counts for the next one, and
/// a restart of this listener ends none.
fn serve(stream: TcpStream) -> io::Result<()> {
    stream.set_read_timeout(None)?;
    stream.set_nodelay(true)?;
    let input = OwnedFd::from(stream.try_clone()?);
    let mut child = Command::new(paths::own_exe()?)
        .args(["serve", "--socket"])
        .stdin(input)
        .stdout(OwnedFd::from(stream))
        .spawn()?;
    child.wait().map(drop)
}

#[cfg(test)]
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
        assert_eq!(sender_of(row.as_bytes(), peer, own).unwrap(), (0, 123));
        for bad in [row.replace(" 01 ", " 06 "), row.replace("123", "0"), row.repeat(2)] {
            assert!(sender_of(bad.as_bytes(), peer, own).is_err());
        }
        assert!(trusted_uid(65534).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_sender_is_known() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (stream, peer) = listener.accept().unwrap();
        let table = std::fs::read_to_string("/proc/net/tcp").unwrap();
        let own = stream.local_addr().unwrap();
        let uid = rustix::process::geteuid().as_raw();
        assert_eq!(sender_of(table.as_bytes(), peer, own).unwrap().0, uid);
        let other = SocketAddr::new("127.0.0.2".parse().unwrap(), peer.port());
        assert!(sender_of(table.as_bytes(), other, own).is_err());
        drop(client);
    }
}
