//! Asks the Tailscale of this machine who an address of the tailnet is.

#[cfg(unix)]
use std::io::Write;
use std::io::{self, Read};
use std::net::SocketAddr;
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::devices::Device;
use crate::json::Json;

const WAIT: Duration = Duration::from_secs(5);
const MAX_ANSWER: usize = 4 << 20;
#[cfg(unix)]
const SOCKETS: [&str; 3] = [
    "/run/tailscale/tailscaled.sock",
    "/var/run/tailscale/tailscaled.sock",
    "/var/run/tailscaled.socket",
];

pub struct Tailscale {
    #[cfg_attr(windows, allow(dead_code))]
    socket: Option<PathBuf>,
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid tailscaled response")
}

impl Tailscale {
    pub fn new(socket: Option<PathBuf>) -> Self {
        Self { socket }
    }

    #[cfg(target_os = "linux")]
    fn connect(socket: &std::path::Path) -> io::Result<UnixStream> {
        use rustix::net::{self, AddressFamily, SocketAddrUnix, SocketFlags, SocketType};

        // A full Unix accept queue must not block an admission worker.
        let fd = net::socket_with(
            AddressFamily::UNIX,
            SocketType::STREAM,
            SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
            None,
        )?;
        net::connect(&fd, &SocketAddrUnix::new(socket)?)?;
        let stream = UnixStream::from(fd);
        stream.set_nonblocking(false)?;
        Ok(stream)
    }

    #[cfg(all(unix, not(target_os = "linux")))]
    fn connect(socket: &std::path::Path) -> io::Result<UnixStream> {
        UnixStream::connect(socket)
    }

    /// Windows has no socket for others: the program of Tailscale answers.
    #[cfg(windows)]
    fn ask(&self, _path: &str, command: &[&str], deadline: Instant) -> io::Result<Json> {
        use windows_sys::Win32::UI::Shell::FOLDERID_ProgramFiles;
        // Not from the environment: the user can change that, and the listener with
        // administrator rights would start another program with them.
        let program =
            crate::elevated::known_folder(&FOLDERID_ProgramFiles)?.join(r"Tailscale\tailscale.exe");
        ask_program(&program, command, deadline)
    }

    #[cfg(unix)]
    fn ask(&self, path: &str, _command: &[&str], deadline: Instant) -> io::Result<Json> {
        let socket = self
            .socket
            .clone()
            .or_else(|| SOCKETS.iter().map(PathBuf::from).find(|path| path.exists()));
        let Some(socket) = socket else {
            #[cfg(target_os = "macos")]
            return ask_app(
                "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
                _command,
                deadline,
            );
            #[cfg(not(target_os = "macos"))]
            return Err(io::Error::other("no tailscaled socket"));
        };
        let mut stream = Self::connect(&socket)?;
        crate::listen::trusted_uid(crate::paths::peer_uid(&stream)?)?;
        let head = format!(
            "GET /localapi/v0/{path} HTTP/1.0\r\nHost: local-tailscaled.sock\r\nConnection: close\r\n\r\n"
        );
        let mut request = head.as_bytes();
        while !request.is_empty() {
            stream.set_write_timeout(Some(left(deadline)?))?;
            let n = stream.write(request)?;
            if n == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            request = &request[n..];
        }
        response(&read_answer(&mut stream, deadline)?)
    }

    pub fn own_login(&self, deadline: Instant) -> io::Result<Option<(u64, String)>> {
        let status = self.ask(
            "status?peers=false",
            &["status", "--json", "--peers=false"],
            deadline,
        )?;
        owner(&status, |own| self.who_is(own, deadline))
    }

    /// The addresses of this device in the tailnet.
    #[cfg(windows)]
    pub fn own_addresses(&self, deadline: Instant) -> io::Result<Vec<std::net::IpAddr>> {
        let status = self.ask(
            "status?peers=false",
            &["status", "--json", "--peers=false"],
            deadline,
        )?;
        addresses(&status)
    }

    pub fn who_is(&self, address: SocketAddr, deadline: Instant) -> io::Result<Device> {
        let query = address.to_string().replace('[', "%5B").replace(']', "%5D");
        let whois = self.ask(
            &format!("whois?addr={query}"),
            &["whois", "--json", &address.to_string()],
            deadline,
        )?;
        device(&whois, address)
    }

    pub fn deadline() -> Instant {
        Instant::now() + WAIT
    }
}

fn left(deadline: Instant) -> io::Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|t| !t.is_zero())
        .ok_or_else(|| io::ErrorKind::TimedOut.into())
}

#[cfg(windows)]
fn ask_program(program: &std::path::Path, args: &[&str], deadline: Instant) -> io::Result<Json> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::sync::mpsc;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()?;
    let result = (|| {
        let out = child.stdout.take().ok_or_else(invalid)?;
        let (sender, answer) = mpsc::channel();
        // A thread of its own, so that the deadline holds. It ends with the program.
        std::thread::Builder::new().spawn(move || {
            let mut bytes = Vec::new();
            let read = out.take(MAX_ANSWER as u64 + 1).read_to_end(&mut bytes);
            let _ = sender.send(read.map(|_| bytes));
        })?;
        let answer = answer
            .recv_timeout(left(deadline)?)
            .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))??;
        if answer.len() > MAX_ANSWER {
            return Err(invalid());
        }
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            std::thread::sleep(left(deadline)?.min(Duration::from_millis(10)));
        };
        if !status.success() {
            return Err(io::Error::other("Tailscale command failed"));
        }
        Json::parse(std::str::from_utf8(&answer).map_err(|_| invalid())?).ok_or_else(invalid)
    })();
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

// Use a socket pair so the same size limit and absolute deadline apply to the
// app and LocalAPI, even if a descendant inherits stdout. Never buffer stderr.
#[cfg(any(target_os = "macos", all(test, unix)))]
fn ask_app(program: &str, args: &[&str], deadline: Instant) -> io::Result<Json> {
    use std::os::fd::OwnedFd;
    use std::process::{Command, Stdio};

    left(deadline)?;
    let (mut output, writer) = UnixStream::pair()?;
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(OwnedFd::from(writer))
        .stderr(Stdio::null())
        .spawn()?;
    let result = (|| {
        let answer = read_answer(&mut output, deadline)?;
        // Closing stdout does not imply that the program has exited.
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            std::thread::sleep(left(deadline)?.min(Duration::from_millis(10)));
        };
        left(deadline)?;
        if !status.success() {
            return Err(io::Error::other("Tailscale command failed"));
        }
        Json::parse(std::str::from_utf8(&answer).map_err(|_| invalid())?).ok_or_else(invalid)
    })();
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

#[cfg(unix)]
fn read_answer(stream: &mut UnixStream, deadline: Instant) -> io::Result<Vec<u8>> {
    let mut answer = Vec::new();
    let mut buf = [0; 8192];
    loop {
        stream.set_read_timeout(Some(left(deadline)?))?;
        let n = stream.read(&mut buf)?;
        left(deadline)?;
        if n == 0 {
            return Ok(answer);
        }
        if answer.len() + n > MAX_ANSWER {
            return Err(invalid());
        }
        answer.extend_from_slice(&buf[..n]);
    }
}

// HTTP/1.0 with connection close. Reject ambiguous framing, even for a valid JSON prefix.
#[cfg(unix)]
fn response(answer: &[u8]) -> io::Result<Json> {
    let text = std::str::from_utf8(answer).map_err(|_| invalid())?;
    let (head, body) = text.split_once("\r\n\r\n").ok_or_else(invalid)?;
    let mut lines = head.split("\r\n");
    let status = lines.next().ok_or_else(invalid)?;
    if !(status.starts_with("HTTP/1.0 200 ") || status.starts_with("HTTP/1.1 200 "))
        || status.contains(['\n', '\r'])
    {
        return Err(invalid());
    }
    let mut length = false;
    for line in lines {
        let (key, value) = line.split_once(':').ok_or_else(invalid)?;
        if key.is_empty()
            || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            || value.contains(['\n', '\r', '\0'])
            || key.eq_ignore_ascii_case("transfer-encoding")
        {
            return Err(invalid());
        }
        if key.eq_ignore_ascii_case("content-length") {
            let value = value.trim_matches([' ', '\t']);
            if length
                || !value.bytes().all(|b| b.is_ascii_digit())
                || value.parse::<usize>().ok() != Some(body.len())
            {
                return Err(invalid());
            }
            length = true;
        }
    }
    Json::parse(body).ok_or_else(invalid)
}

fn tagged(node: &Json) -> io::Result<bool> {
    match node.get("Tags") {
        None => Ok(false),
        Some(Json::Plain(v)) if v == "null" => Ok(false),
        Some(Json::List(tags))
            if tags.iter().all(|tag| {
                tag.text()
                    .is_some_and(|s| s.starts_with("tag:") && s.len() > 4)
            }) =>
        {
            Ok(!tags.is_empty())
        }
        _ => Err(invalid()),
    }
}

fn user_id(node: &Json, key: &str) -> io::Result<u64> {
    let Some(Json::Plain(id)) = node.get(key) else {
        return Err(invalid());
    };
    id.parse().ok().filter(|id| *id != 0).ok_or_else(invalid)
}

fn login(user: &Json, id: u64) -> io::Result<String> {
    let name = user
        .get("LoginName")
        .and_then(Json::text)
        .ok_or_else(invalid)?;
    if user_id(user, "ID")? != id || !valid_login(name) {
        return Err(invalid());
    }
    Ok(name.to_owned())
}

pub fn valid_login(name: &str) -> bool {
    !name.is_empty()
        && !name.eq_ignore_ascii_case("tagged-devices")
        && !name.chars().any(|c| c.is_control() || c.is_whitespace())
}

/// `who_is` is asked for an address of this device when the status names no users.
fn owner(
    status: &Json,
    who_is: impl FnOnce(SocketAddr) -> io::Result<Device>,
) -> io::Result<Option<(u64, String)>> {
    if status.get("BackendState").and_then(Json::text) != Some("Running") {
        return Err(io::Error::other("tailscaled is not connected"));
    }
    let own = status.get("Self").ok_or_else(invalid)?;
    if tagged(own)? {
        return Ok(None);
    }
    let id = user_id(own, "UserID")?;
    let login = match status.get("User") {
        // Tailscale before 1.100.0 leaves the users out together with the peers.
        None => login_of_address(status, id, who_is)?,
        Some(Json::Plain(v)) if v == "null" => login_of_address(status, id, who_is)?,
        Some(users) => login(users.get(&id.to_string()).ok_or_else(invalid)?, id)?,
    };
    Ok(Some((id, login)))
}

/// The login of this device from a whois, which must name the user `id` of the status.
fn login_of_address(
    status: &Json,
    id: u64,
    who_is: impl FnOnce(SocketAddr) -> io::Result<Device>,
) -> io::Result<String> {
    let own = addresses(status)?[0];
    let device = who_is(SocketAddr::new(own, 0))?;
    if device.user_id != id {
        return Err(invalid());
    }
    device.login.ok_or_else(invalid)
}

/// Never empty.
fn addresses(status: &Json) -> io::Result<Vec<std::net::IpAddr>> {
    let Some(Json::List(list)) = status.get("Self").and_then(|own| own.get("TailscaleIPs")) else {
        return Err(invalid());
    };
    let all: Option<Vec<_>> = list.iter().map(|ip| ip.text()?.parse().ok()).collect();
    all.filter(|all| !all.is_empty()).ok_or_else(invalid)
}

fn device(whois: &Json, address: SocketAddr) -> io::Result<Device> {
    let node = whois.get("Node").ok_or_else(invalid)?;
    let text = |key: &str| {
        node.get(key)
            .and_then(Json::text)
            .filter(|s| crate::devices::valid_entry(s))
            .ok_or_else(invalid)
    };
    let id = text("StableID")?;
    let name = text("Name")?;
    if id.contains('.') {
        return Err(invalid());
    }
    let Some(Json::List(addresses)) = node.get("Addresses") else {
        return Err(invalid());
    };
    let ip = address.ip();
    let host = format!("{ip}/{}", if ip.is_ipv4() { 32 } else { 128 });
    if !addresses.iter().any(|a| a.text() == Some(host.as_str()))
        || node
            .get("Expired")
            .is_some_and(|v| !matches!(v, Json::Plain(p) if p == "false"))
    {
        return Err(invalid());
    }
    let user_id = user_id(node, "User")?;
    let login = if tagged(node)? {
        None
    } else {
        let profile = whois.get("UserProfile").ok_or_else(invalid)?;
        Some(login(profile, user_id)?)
    };
    Ok(Device {
        name: name.into(),
        id: id.into(),
        login,
        user_id,
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn only_a_complete_unambiguous_answer_counts() {
        assert!(response(b"HTTP/1.0 200 OK\r\nContent-Length: 2\r\n\r\n{}").is_ok());
        for answer in [
            &b"bad 200 OK\r\n\r\n{}"[..],
            b"HTTP/1.0 200 OK\r\nContent-Length: 3\r\n\r\n{}",
            b"HTTP/1.0 200 OK\r\nContent-Length: 2\r\ncontent-length: 2\r\n\r\n{}",
            b"HTTP/1.0 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{}",
            b"HTTP/1.0 200 OK\r\n\r\n\"\xff\"",
        ] {
            assert!(response(answer).is_err());
        }
    }

    #[test]
    fn slow_and_oversized_replies_fail() {
        let (mut client, mut server) = UnixStream::pair().unwrap();
        server.write_all(b"HTTP/1.0 200 OK\r\n\r\n{}").unwrap();
        assert!(read_answer(&mut client, Instant::now()).is_err());
        let writer = std::thread::spawn(move || {
            let _ = server.write_all(&vec![b' '; MAX_ANSWER]);
        });
        let err = read_answer(&mut client, Tailscale::deadline()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        drop(client);
        writer.join().unwrap();
    }

    #[test]
    fn app_requires_bounded_output_and_a_successful_exit_before_the_deadline() {
        let run = |script: &str, limit| ask_app("/bin/sh", &["-c", script], Instant::now() + limit);
        assert!(run("printf '{}'", WAIT).is_ok());
        assert!(run("printf '{}'; exit 1", WAIT).is_err());
        assert!(run("printf '{'", WAIT).is_err());
        // Valid JSON even if a reader silently truncates it after MAX_ANSWER.
        let err = run("printf '{}%4194304s' ''", WAIT).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        for script in ["exec sleep 10", "printf '{}'; exec 1>&-; exec sleep 10"] {
            let start = Instant::now();
            let err = run(script, Duration::from_millis(200)).unwrap_err();
            assert!(matches!(
                err.kind(),
                io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
            ));
            assert!(start.elapsed() < WAIT);
        }
    }

    #[test]
    fn owner_must_be_live_and_consistent() {
        let status = r#"{"BackendState":"Running","Self":{"UserID":42,"Tags":null},"User":{"42":{"ID":42,"LoginName":"me"}}}"#;
        let owner = |status: &Json| owner(status, |_| panic!("the status has the user"));
        assert_eq!(
            owner(&Json::parse(status).unwrap()).unwrap(),
            Some((42, "me".to_owned()))
        );
        for bad in [
            status.replace("Running", "Stopped"),
            status.replace("\"me\"", "\"Tagged-Devices\""),
            status.replace("null", "false"),
            status.replace("null", "[null]"),
            status.replace("42", "0"),
            status.replace("\"ID\":42", "\"ID\":1"),
            status.replace("\"me\"", "\" \""),
            status.replace("{\"42\"", "{\"7\""),
            status.replace("{\"42\":{\"ID\":42,\"LoginName\":\"me\"}}", "{}"),
        ] {
            assert!(owner(&Json::parse(&bad).unwrap()).is_err());
        }
    }

    #[test]
    fn a_status_without_users_needs_a_whois_of_the_same_user() {
        let status = r#"{"BackendState":"Running","Self":{"UserID":42,"Tags":null,"TailscaleIPs":["100.64.0.9","fd7a::9"]},"User":null}"#;
        let who = r#"{"Node":{"StableID":"n9CNTRL","Name":"own.tail.","Addresses":["100.64.0.9/32","fd7a::9/128"],"User":42,"Tags":null},"UserProfile":{"ID":42,"LoginName":"me"}}"#;
        let ask = |status: &str, who: &str| {
            owner(&Json::parse(status).unwrap(), |own| {
                assert_eq!(own.ip().to_string(), "100.64.0.9");
                device(&Json::parse(who).unwrap(), own)
            })
        };
        let me = Some((42, "me".to_owned()));
        assert_eq!(ask(status, who).unwrap(), me);
        assert_eq!(ask(&status.replace(",\"User\":null", ""), who).unwrap(), me);
        for bad in [
            // Another user, in the two places and in one.
            who.replace("42", "7"),
            who.replace("\"ID\":42", "\"ID\":7"),
            who.replace("\"User\":42", "\"User\":7"),
            // No login.
            who.replace(",\"LoginName\":\"me\"", ""),
            who.replace("\"me\"", "\"\""),
            who.replace("\"me\"", "\"tagged-devices\""),
            who.replace("\"UserProfile\"", "\"Other\""),
            // Tags, which the status does not have.
            who.replace("null", "[\"tag:server\"]"),
            // Another device.
            who.replace("100.64.0.9", "100.64.0.8"),
        ] {
            assert!(ask(status, &bad).is_err(), "{bad}");
        }
        for bad in [
            status.replace("[\"100.64.0.9\",\"fd7a::9\"]", "[]"),
            status.replace("\"100.64.0.9\",", "\"\","),
            status.replace("TailscaleIPs", "Other"),
            status.replace("\"User\":null", "\"User\":{}"),
            status.replace("\"User\":null", "\"User\":false"),
        ] {
            assert!(ask(&bad, who).is_err(), "{bad}");
        }
        assert!(
            owner(&Json::parse(status).unwrap(), |_| Err(invalid())).is_err(),
            "a whois that fails"
        );
        // A device with tags has no user, and nobody asks for one.
        let tagged = status.replace("\"Tags\":null", "\"Tags\":[\"tag:server\"]");
        let asked = owner(&Json::parse(&tagged).unwrap(), |_| panic!("asked"));
        assert_eq!(asked.unwrap(), None);
    }

    #[test]
    fn identity_must_match_the_queried_address_and_profile() {
        let who = r#"{"Node":{"StableID":"n1CNTRL","Name":"one.tail.","Addresses":["fd7a::1/128"],"User":42,"Tags":null},"UserProfile":{"ID":42,"LoginName":"me"}}"#;
        let addr = "[fd7a::1]:9092".parse().unwrap();
        assert!(device(&Json::parse(who).unwrap(), addr).is_ok());
        for bad in [
            who.replace("null", "{}"),
            who.replace("n1CNTRL", ""),
            who.replace("n1CNTRL", "one.tail."),
            who.replace("one.tail.", ""),
            who.replace("fd7a::1", "fd7a::2"),
            who.replace("\"ID\":42", "\"ID\":7"),
            who.replace("\"me\"", "\"TAGGED-DEVICES\""),
            who.replace("\"Tags\"", "\"Expired\":true,\"Tags\""),
        ] {
            assert!(device(&Json::parse(&bad).unwrap(), addr).is_err());
        }
    }
}
