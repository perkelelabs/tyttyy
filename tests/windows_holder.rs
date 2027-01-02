//! A holder keeps its PowerShell while clients come and go.
#![cfg(windows)]

mod windows_client;

use tyttyy::holder;
use tyttyy::proto::{HolderReply, HolderRequest, SessionEvent};
use windows_client::{Client, end, tyttyy_exe};

#[test]
fn session_outlives_its_client() {
    let state = std::env::temp_dir().join(format!("tyttyy-test-{}", std::process::id()));
    std::fs::create_dir_all(state.join("sessions")).expect("state");
    let id = "0123456789abcdef";
    let args: Vec<String> = [
        "__holder",
        "--id",
        id,
        "--state-dir",
        state.to_str().expect("path"),
        "--rows",
        "24",
        "--cols",
        "80",
    ]
    .map(String::from)
    .to_vec();
    let exe = tyttyy_exe();
    holder::spawn_detached_holder(&exe, &args, &state.join("holder.log")).expect("holder");
    let socket = tyttyy::paths::socket_path(&state, id);

    let mut first = Client::connect(&socket);
    first.attach();
    first.expect(">");
    first.type_line(1, "$kept = 'still-here'; Write-Output \"set-$(1+1)\"");
    first.expect("set-2");
    first
        .writer
        .shutdown(std::net::Shutdown::Both)
        .expect("close");
    drop(first);

    let summary = holder::query_holder_info(&socket).expect("info");
    assert_eq!(summary.id, id);

    let mut second = Client::connect(&socket);
    second.attach();
    // The screen from before, and the variable of the same shell.
    second.expect("set-2");
    second.type_line(1, "Write-Output \"$kept-$(2+3)\"");
    second.expect("still-here-5");

    second.type_line(2, "exit 3");
    let code = second.until("Exited", |_, reply| match reply {
        HolderReply::Event(SessionEvent::Exited { status, .. }) => Some(status.code),
        _ => None,
    });
    assert_eq!(code, Some(3));

    end(second, &socket);
    let _ = std::fs::remove_dir_all(state);
}

/// The flags that start the holder must not turn Ctrl+C off for the programs in the session.
#[test]
fn ctrl_c_ends_the_program_in_the_foreground() {
    let state = std::env::temp_dir().join(format!("tyttyy-ctrl-c-{}", std::process::id()));
    std::fs::create_dir_all(state.join("sessions")).expect("state");
    let id = "0123456789abcdee";
    let args: Vec<String> = [
        "__holder",
        "--id",
        id,
        "--state-dir",
        state.to_str().expect("path"),
        "--rows",
        "24",
        "--cols",
        "80",
        "--",
        "cmd.exe",
        "/d",
    ]
    .map(String::from)
    .to_vec();
    let exe = tyttyy_exe();
    holder::spawn_detached_holder(&exe, &args, &state.join("holder.log")).expect("holder");
    let socket = tyttyy::paths::socket_path(&state, id);
    let mut client = Client::connect(&socket);
    client.attach();
    client.expect(">");
    client.type_line(1, "ping -n 90 127.0.0.1");
    client.expect("TTL");
    client.send(HolderRequest::Input {
        seq: 2,
        data: vec![3],
    });
    client.type_line(3, "set /a 4000+242");
    client.expect("4242");
    client.type_line(4, "exit");
    client.until("Exited", |_, reply| {
        matches!(reply, HolderReply::Event(SessionEvent::Exited { .. })).then_some(())
    });
    end(client, &socket);
    let _ = std::fs::remove_dir_all(state);
}
