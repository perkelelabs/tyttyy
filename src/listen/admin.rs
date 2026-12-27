//! `tyttyy listen --admin`: sessions with administrator rights for listed devices. It is
//! installed once at the machine (`contrib/windows/install-admin.ps1`) and runs as a task
//! with the highest rights.
//!
//! An ordinary program of the user must not get in. It can set up `tailscale serve`, so
//! nothing that comes through that is trusted: this listens at the addresses of the tailnet
//! itself and takes the address of a device from the connection. It refuses the addresses of
//! this machine. The list of devices is next to the program, in a folder that only
//! administrators can write to, and holds ids only. A policy of Tailscale, which only
//! administrators can set, keeps the control server that says whose an address is.

use std::io;
use std::net::{IpAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::thread;
use std::time::Instant;

use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
use windows_sys::Win32::UI::Shell::FOLDERID_ProgramFiles;

use super::{ADMIN_PORT, Counter, reserve, serve};
use crate::devices::Devices;
use crate::elevated;
use crate::tailscale::Tailscale;

struct Guard {
    tailscale: Tailscale,
    own: Vec<IpAddr>,
    owner: (u64, String),
    devices: Devices,
}

pub fn run_from_args(args: &[String]) -> Result<(), String> {
    let port = match args {
        [] => ADMIN_PORT,
        [flag, port] if flag == "--port" => port.parse().map_err(|_| "invalid --port")?,
        _ => return Err("listen --admin takes only --port".into()),
    };
    run(port).map_err(|e| e.to_string())
}

fn run(port: u16) -> io::Result<()> {
    if !elevated::is_elevated() {
        return Err(io::Error::other("--admin needs administrator rights"));
    }
    let exe = std::env::current_exe()?;
    let folder = exe.parent().ok_or_else(|| io::Error::other("no folder"))?;
    if !folder.starts_with(elevated::known_folder(&FOLDERID_ProgramFiles)?) {
        return Err(io::Error::other(
            "--admin runs only from Program Files: ordinary programs must not replace it",
        ));
    }
    if !control_server_is_locked() {
        return Err(io::Error::other(
            "--admin needs the Tailscale policy LoginURL, so that no other program can \
             change the control server: see contrib/windows/install-admin.ps1",
        ));
    }
    super::keep_std_handles();
    let tailscale = Tailscale::new(None);
    let (id, login) = super::wait_for_owner(&tailscale, None)?;
    let owner = (
        id.ok_or_else(|| io::Error::other("--admin needs a device of a user, without tags"))?,
        login,
    );
    let own = tailscale.own_addresses(Tailscale::deadline())?;
    let devices = Devices::new(Vec::new(), Some(folder.join("admin-devices")), None).only_ids();
    eprintln!(
        "tyttyy: administrator rights: who gets in, of {}: {}",
        owner.1,
        devices.describe()
    );
    let listeners = own
        .iter()
        .map(|&ip| TcpListener::bind((ip, port)))
        .collect::<io::Result<Vec<_>>>()?;
    let guard = Arc::new(Guard {
        tailscale,
        own,
        owner,
        devices,
    });
    let (unknown, total) = (Counter::default(), Counter::default());
    let accepting: Vec<_> = listeners
        .into_iter()
        .map(|listener| {
            let (guard, unknown, total) = (guard.clone(), unknown.clone(), total.clone());
            thread::spawn(move || accept(listener, guard, unknown, total))
        })
        .collect();
    for thread in accepting {
        let _ = thread.join();
    }
    Ok(())
}

fn accept(listener: TcpListener, guard: Arc<Guard>, unknown: Counter, total: Counter) {
    if let Ok(address) = listener.local_addr() {
        eprintln!("tyttyy: listening on {address}");
    }
    for stream in listener.incoming() {
        let stream = match stream {
            Ok(stream) => stream,
            Err(err) => {
                eprintln!("tyttyy: {err}");
                thread::sleep(std::time::Duration::from_millis(100));
                continue;
            }
        };
        let Some((connection, ticket)) = reserve(&total, &unknown) else {
            continue;
        };
        let guard = guard.clone();
        let handle = move || {
            let _connection = connection;
            let admission = guard.admit(&stream);
            drop(ticket);
            let result = match admission {
                Ok(options) => serve(stream, options),
                Err(err) => {
                    eprintln!("tyttyy: refused a connection: {err}");
                    return;
                }
            };
            if let Err(err) = result {
                eprintln!("tyttyy: {err}");
            }
        };
        if let Err(err) = thread::Builder::new().spawn(handle) {
            eprintln!("tyttyy: {err}");
        }
    }
}

impl Guard {
    fn admit(&self, stream: &TcpStream) -> io::Result<Vec<std::ffi::OsString>> {
        let address = stream.peer_addr()?;
        let ip = address.ip().to_canonical();
        // A program of this machine connects from one of its own addresses.
        if ip.is_loopback() || self.own.contains(&ip) {
            return Err(io::Error::other("it is from this machine"));
        }
        let deadline: Instant = Tailscale::deadline();
        let device = self.tailscale.who_is(address, deadline)?;
        if self.tailscale.own_login(deadline)?.as_ref() != Some(&self.owner) {
            return Err(io::Error::other("the local owner changed"));
        }
        let of_owner = device.user_id == self.owner.0
            && device
                .login
                .as_ref()
                .is_some_and(|login| login.eq_ignore_ascii_case(&self.owner.1));
        let checked = match of_owner {
            true => self.devices.check(&device),
            false => Err(io::Error::other("it is not of this user")),
        };
        checked.map_err(|why| {
            let name = device.name.trim_end_matches('.');
            io::Error::other(format!("{name} (id {}, {address}): {why}", device.id))
        })?;
        let mut options = self.devices.options();
        options.extend([
            "--peer-name".into(),
            device.name.into(),
            "--peer-id".into(),
            device.id.into(),
        ]);
        Ok(options)
    }
}

/// Is the policy there that fixes the control server of Tailscale?
fn control_server_is_locked() -> bool {
    let wide = |text: &str| text.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let mut size = 0;
    // SAFETY: the names end with NUL; without a buffer only the size is asked.
    let result = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            wide(r"SOFTWARE\Policies\Tailscale").as_ptr(),
            wide("LoginURL").as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut size,
        )
    };
    // More than the NUL at the end.
    result == 0 && size > 2
}
