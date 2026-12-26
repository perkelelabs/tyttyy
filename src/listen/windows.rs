//! Which program is at the other end of a connection on the loopback.

use std::io;
use std::net::SocketAddr;

use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE, NO_ERROR};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    GetExtendedTcpTable, MIB_TCP_STATE_ESTAB, MIB_TCPROW_OWNER_PID, TCP_TABLE_OWNER_PID_CONNECTIONS,
};
use windows_sys::Win32::Networking::WinSock::AF_INET;
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Services::{
    CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceStatusEx, SC_MANAGER_CONNECT,
    SC_STATUS_PROCESS_INFO, SERVICE_QUERY_STATUS, SERVICE_STATUS_PROCESS,
};

/// The process that owns the socket at `peer`, connected to us at `own`.
pub fn sender(peer: SocketAddr, own: SocketAddr) -> io::Result<u32> {
    let bad = || io::Error::other("no unique established proxy socket");
    // As the table has them: address and port in network order.
    let written = |address: SocketAddr| match address {
        SocketAddr::V4(v4) if v4.ip().is_loopback() => Ok((
            u32::from_ne_bytes(v4.ip().octets()),
            u32::from(v4.port().to_be()),
        )),
        _ => Err(bad()),
    };
    let (peer, own) = (written(peer)?, written(own)?);

    let mut size = 0;
    // u32 elements, for the alignment of the rows.
    let mut table: Vec<u32> = Vec::new();
    // The table can grow between the two calls.
    for _ in 0..5 {
        table.resize((size as usize).div_ceil(4), 0);
        let pointer = if table.is_empty() {
            std::ptr::null_mut()
        } else {
            table.as_mut_ptr().cast()
        };
        // SAFETY: the buffer has `size` bytes, or is absent for the query of the size.
        let result = unsafe {
            GetExtendedTcpTable(
                pointer,
                &mut size,
                0,
                u32::from(AF_INET),
                TCP_TABLE_OWNER_PID_CONNECTIONS,
                0,
            )
        };
        if result == NO_ERROR && !table.is_empty() {
            // The number of rows, then the rows.
            let count = table[0] as usize;
            let row_len = size_of::<MIB_TCPROW_OWNER_PID>() / 4;
            let mut found = table[1..]
                .chunks_exact(row_len)
                .take(count)
                .filter_map(|row| {
                    // state, local address, local port, remote address, remote port, pid
                    (row[0] == MIB_TCP_STATE_ESTAB as u32
                        && (row[1], row[2]) == peer
                        && (row[3], row[4]) == own)
                        .then_some(row[5])
                });
            return match (found.next(), found.next()) {
                (Some(pid), None) if pid != 0 => Ok(pid),
                _ => Err(bad()),
            };
        }
    }
    Err(bad())
}

/// The service `Tailscale`, or the `tailscaled.exe` that the service runs.
pub fn check_is_tailscale(pid: u32) -> io::Result<()> {
    let service = service_pid("Tailscale")?;
    if pid == service {
        return Ok(());
    }
    match parent_and_name(pid)? {
        (parent, name) if parent == service && name.eq_ignore_ascii_case("tailscaled.exe") => {
            Ok(())
        }
        (_, name) => Err(io::Error::other(format!(
            "the connection is from {name} (process {pid}), not from Tailscale"
        ))),
    }
}

fn service_pid(name: &str) -> io::Result<u32> {
    let name: Vec<u16> = name.encode_utf16().chain([0]).collect();
    // SAFETY: the name ends with NUL, each handle is closed once, and the buffer of the
    // status has its size.
    unsafe {
        let manager = OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT);
        if manager.is_null() {
            return Err(io::Error::last_os_error());
        }
        let service = OpenServiceW(manager, name.as_ptr(), SERVICE_QUERY_STATUS);
        let mut status: SERVICE_STATUS_PROCESS = std::mem::zeroed();
        let mut needed = 0;
        let ok = !service.is_null()
            && QueryServiceStatusEx(
                service,
                SC_STATUS_PROCESS_INFO,
                (&raw mut status).cast(),
                size_of::<SERVICE_STATUS_PROCESS>() as u32,
                &mut needed,
            ) != 0;
        let error = io::Error::last_os_error();
        if !service.is_null() {
            CloseServiceHandle(service);
        }
        CloseServiceHandle(manager);
        match status.dwProcessId {
            _ if !ok => Err(error),
            0 => Err(io::Error::other("the Tailscale service does not run")),
            pid => Ok(pid),
        }
    }
}

fn parent_and_name(pid: u32) -> io::Result<(u32, String)> {
    // SAFETY: the entry has its size, and the snapshot is closed once.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        let mut more = Process32FirstW(snapshot, &mut entry);
        let mut found = None;
        while more != 0 {
            if entry.th32ProcessID == pid {
                let end = entry.szExeFile.iter().position(|&c| c == 0);
                let name = &entry.szExeFile[..end.unwrap_or(entry.szExeFile.len())];
                found = Some((entry.th32ParentProcessID, String::from_utf16_lossy(name)));
                break;
            }
            more = Process32NextW(snapshot, &mut entry);
        }
        CloseHandle(snapshot);
        found.ok_or_else(|| io::Error::other("the proxy process is gone"))
    }
}
