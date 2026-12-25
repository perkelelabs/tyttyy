//! `tyttyy listen`: the sessions of this machine for the other devices of its user in the
//! tailnet. `tailscale serve` brings the connections with a PROXY protocol header, and Tailscale
//! tells whose device that is. Each connection that gets in has a `tyttyy serve` of its own.

use std::ffi::OsString;
use std::io::{self, Read};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crate::devices::{Device, Devices};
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
    pub address: IpAddr,
    pub port: u16,
    /// `None`: the user of this device.
    pub owner: Option<String>,
    /// The devices of the owner that get in: names or ids, and a file with more of them.
    pub devices: Vec<String>,
    pub devices_file: Option<PathBuf>,
    /// The socket of `tailscaled`; `None`: at its usual place.
    pub tailscaled: Option<PathBuf>,
    /// `false`: whoever connects gets in, and there is no header.
    pub check_identity: bool,
}

struct Guard {
    owner: String,
    devices: Devices,
    tailscale: Tailscale,
}

/// Serves until the process ends.
pub fn run(config: Config) -> io::Result<()> {
    if config.check_identity && !config.address.is_loopback() {
        // The header is only worth something when nobody else can send one.
        return Err(io::Error::other(
            "another address than 127.0.0.1 needs --no-identity-check",
        ));
    }
    if !config.check_identity && (!config.devices.is_empty() || config.devices_file.is_some()) {
        return Err(io::Error::other(
            "--no-identity-check cannot tell which device it is: leave out the devices",
        ));
    }
    let listener = TcpListener::bind((config.address, config.port))?;
    let guard = match config.check_identity {
        true => {
            let tailscale = Tailscale::new(config.tailscaled);
            let owner = match config.owner {
                Some(owner) => owner,
                None => wait_for_owner(&tailscale)?,
            };
            let usual = paths::devices_file();
            let devices = Devices::new(config.devices, config.devices_file, usual);
            eprintln!("tyttyy: who gets in, of {owner}: {}", devices.describe());
            Some(Arc::new(Guard {
                owner,
                devices,
                tailscale,
            }))
        }
        false => {
            eprintln!("tyttyy: whoever connects gets in (--no-identity-check)");
            None
        }
    };
    eprintln!("tyttyy: listening on {}", listener.local_addr()?);
    let (unknown, known) = (Counter::default(), Counter::default());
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
        let Some(ticket) = unknown.enter(MAX_UNKNOWN) else {
            continue;
        };
        let (guard, known) = (guard.clone(), known.clone());
        let handle = move || {
            let options = match guard.as_ref().map(|guard| guard.admit(&stream)) {
                None => Vec::new(),
                Some(Ok(options)) => options,
                Some(Err(err)) => {
                    eprintln!("tyttyy: refused a connection: {err}");
                    return;
                }
            };
            drop(ticket);
            let Some(_ticket) = known.enter(MAX_CONNECTIONS) else {
                eprintln!("tyttyy: too many connections");
                return;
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

/// The owner is the user of this device. `tailscaled` can start later than this program.
fn wait_for_owner(tailscale: &Tailscale) -> io::Result<String> {
    let mut told = false;
    loop {
        match tailscale.own_login() {
            Ok(Some(login)) => return Ok(login),
            Ok(None) => {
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

impl Drop for Ticket {
    fn drop(&mut self) {
        self.0.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Guard {
    /// The options for the server of the connection, which goes on with the check of the device.
    fn admit(&self, stream: &TcpStream) -> io::Result<Vec<OsString>> {
        #[cfg(target_os = "linux")]
        self.check_sender(stream)?;
        let address = read_header(&mut Deadline(stream, Instant::now() + HEADER_WAIT))?;
        let device = self.tailscale.who_is(address)?;
        let checked = match &device.login {
            Some(login) if login.eq_ignore_ascii_case(&self.owner) => self.devices.check(&device),
            Some(_) => Err(io::Error::other("it is of another user")),
            None => Err(io::Error::other("it has no user")),
        };
        // The user can copy the name or the id to the list.
        checked.map_err(|why| {
            let name = device.name.trim_end_matches('.');
            io::Error::other(format!("{name} (id {}, {address}): {why}", device.id))
        })?;
        let Device { name, id, .. } = device;
        let mut options: Vec<OsString> = [
            "--peer-name".into(),
            name.into(),
            "--peer-id".into(),
            id.into(),
        ]
        .into();
        options.extend(self.devices.options());
        Ok(options)
    }

    /// Another user of this machine can connect too and write any header. So the connection must
    /// come from the user that runs `tailscaled`, or from the user of this process, who can
    /// reach the sessions anyway.
    #[cfg(target_os = "linux")]
    fn check_sender(&self, stream: &TcpStream) -> io::Result<()> {
        use std::os::unix::fs::MetadataExt;
        let table = std::fs::read_to_string("/proc/net/tcp")?;
        let uid = uid_of(&table, stream.peer_addr()?, stream.local_addr()?)
            .ok_or_else(|| io::Error::other("the sender is not known"))?;
        // In a container the number of the other user can look different: the same one as here.
        let daemon = self
            .tailscale
            .socket()
            .and_then(|path| path.metadata().ok());
        let trusted = [
            Some(0),
            Some(rustix::process::geteuid().as_raw()),
            daemon.map(|socket| socket.uid()),
        ];
        match trusted.contains(&Some(uid)) {
            true => Ok(()),
            false => Err(io::Error::other(format!("it is from the local user {uid}"))),
        }
    }
}

/// The user of the socket at the other end of a connection inside this machine.
#[cfg(target_os = "linux")]
fn uid_of(table: &str, peer: SocketAddr, own: SocketAddr) -> Option<u32> {
    let written = |address: SocketAddr| match address.ip() {
        IpAddr::V4(ip) => {
            let ip = u32::from_ne_bytes(ip.octets());
            Some(format!("{ip:08X}:{:04X}", address.port()))
        }
        IpAddr::V6(_) => None,
    };
    let (peer, own) = (written(peer)?, written(own)?);
    table.lines().find_map(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let found = *fields.get(1)? == peer && *fields.get(2)? == own;
        found.then(|| fields.get(7)?.parse().ok()).flatten()
    })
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
        (&mut &*self.0).read(buf)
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
    let mut rest = vec![0; len];
    from.read_exact(&mut rest)?;
    let port = |at: usize| u16::from_be_bytes([rest[at], rest[at + 1]]);
    // 0x20 is a connection of the proxy itself, for no other device.
    match (start[12], start[13]) {
        (0x21, 0x11) if len >= 12 => {
            let ip: [u8; 4] = rest[..4].try_into().unwrap();
            Ok((Ipv4Addr::from(ip), port(8)).into())
        }
        (0x21, 0x21) if len >= 36 => {
            let ip: [u8; 16] = rest[..16].try_into().unwrap();
            Ok((Ipv6Addr::from(ip).to_canonical(), port(32)).into())
        }
        _ => Err(bad("no TCP address in the header")),
    }
}

/// Runs `tyttyy serve` for the connection until it ends. A process of its own, as for each
/// client: a failure ends one connection, an update of the program counts for the next one, and
/// a restart of this listener ends none.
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
    fn the_sender_is_known() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (stream, peer) = listener.accept().unwrap();
        let table = std::fs::read_to_string("/proc/net/tcp").unwrap();
        let own = stream.local_addr().unwrap();
        let uid = rustix::process::geteuid().as_raw();
        assert_eq!(uid_of(&table, peer, own), Some(uid));
        let other = SocketAddr::new("127.0.0.2".parse().unwrap(), peer.port());
        assert_eq!(uid_of(&table, other, own), None);
        drop(client);
    }
}
