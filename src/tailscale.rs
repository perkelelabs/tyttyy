//! Asks the Tailscale of this machine who an address of the tailnet is.

use std::io::{self, Read, Write};
use std::net::SocketAddr;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

use crate::devices::Device;
use crate::json::Json;

const WAIT: Duration = Duration::from_secs(5);
const MAX_ANSWER: u64 = 4 << 20;
const SOCKETS: [&str; 3] = [
    "/run/tailscale/tailscaled.sock",
    "/var/run/tailscale/tailscaled.sock",
    "/var/run/tailscaled.socket",
];
/// The app of macOS has no socket for others, but its program can ask it.
const APP: &str = "/Applications/Tailscale.app/Contents/MacOS/Tailscale";

pub struct Tailscale {
    /// The socket of `tailscaled` when it is not at one of the usual places.
    socket: Option<PathBuf>,
}

impl Tailscale {
    pub fn new(socket: Option<PathBuf>) -> Self {
        Self { socket }
    }

    pub fn socket(&self) -> Option<PathBuf> {
        let usual = || SOCKETS.iter().map(PathBuf::from).find(|path| path.exists());
        self.socket.clone().or_else(usual)
    }

    fn ask(&self, path: &str, command: &[&str]) -> io::Result<Json> {
        let answer = match self.socket() {
            Some(socket) => {
                let mut stream = UnixStream::connect(socket)?;
                stream.set_read_timeout(Some(WAIT))?;
                stream.set_write_timeout(Some(WAIT))?;
                // Version 1.0: the answer comes in one piece and ends with the connection.
                let head = format!(
                    "GET /localapi/v0/{path} HTTP/1.0\r\nHost: local-tailscaled.sock\r\n\r\n"
                );
                stream.write_all(head.as_bytes())?;
                let mut answer = Vec::new();
                stream.take(MAX_ANSWER).read_to_end(&mut answer)?;
                let answer = String::from_utf8_lossy(&answer).into_owned();
                let (head, body) = answer
                    .split_once("\r\n\r\n")
                    .ok_or_else(|| io::Error::other("no answer from tailscaled"))?;
                let status = head.lines().next().unwrap_or("");
                if status.split(' ').nth(1) != Some("200") {
                    return Err(io::Error::other(format!("tailscaled: {}", body.trim())));
                }
                body.to_owned()
            }
            None if cfg!(target_os = "macos") => {
                let output = Command::new(APP)
                    .args(command)
                    .stdin(Stdio::null())
                    .output()?;
                if !output.status.success() {
                    let error = String::from_utf8_lossy(&output.stderr).trim().to_owned();
                    return Err(io::Error::other(error));
                }
                String::from_utf8_lossy(&output.stdout).into_owned()
            }
            None => return Err(io::Error::other("there is no socket of tailscaled")),
        };
        Json::parse(&answer).ok_or_else(|| io::Error::other("tailscaled: not JSON"))
    }

    /// The login of the user of this device. `Ok(None)`: a device with tags has no user.
    pub fn own_login(&self) -> io::Result<Option<String>> {
        let status = self.ask("status?peers=false", &["status", "--json", "--peers=false"])?;
        let own = status.get("Self");
        let own = own.ok_or_else(|| io::Error::other("tailscaled is not connected"))?;
        if has_tags(own) {
            return Ok(None);
        }
        let Some(Json::Plain(id)) = own.get("UserID") else {
            return Err(io::Error::other("tailscaled does not know its user"));
        };
        let user = status.get("User").and_then(|users| users.get(id));
        let login = user.and_then(|user| user.get("LoginName")?.text());
        match login {
            Some(login) if !login.is_empty() => Ok(Some(login.to_owned())),
            _ => Err(io::Error::other("tailscaled is not logged in")),
        }
    }

    /// The device with this address.
    pub fn who_is(&self, address: SocketAddr) -> io::Result<Device> {
        let address = address.to_string();
        // The brackets of an IPv6 address.
        let query = address.replace('[', "%5B").replace(']', "%5D");
        let whois = self.ask(
            &format!("whois?addr={query}"),
            &["whois", "--json", &address],
        )?;
        let node = whois.get("Node");
        let node = node.ok_or_else(|| io::Error::other("no node in the answer"))?;
        let text = |key: &str| node.get(key).and_then(Json::text).unwrap_or("").to_owned();
        let login = whois.get("UserProfile").and_then(|u| u.get("LoginName"));
        let login = login
            .and_then(Json::text)
            .filter(|login| !has_tags(node) && !login.is_empty() && *login != "tagged-devices");
        Ok(Device {
            name: text("Name"),
            id: text("StableID"),
            login: login.map(str::to_owned),
        })
    }
}

fn has_tags(node: &Json) -> bool {
    matches!(node.get("Tags"), Some(Json::List(tags)) if !tags.is_empty())
}
