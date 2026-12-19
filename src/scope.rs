//! Transient systemd user scope placement on Linux.
//!
//! Mirrors `pytty-pty::scope`: moving a holder into its own `pyttyd-holder-<id>.scope`
//! keeps it out of the caller's unit or Flatpak session helper cgroup so it survives
//! disconnects and restarts. If `busctl` or a user systemd manager is absent, this is a
//! silent no-op.

#[cfg(target_os = "linux")]
pub fn enter_holder_scope(session_id: &str) {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    const SLICE: &str = "app-com.perkelelabs.Pyttyd.slice";
    const WAIT: Duration = Duration::from_millis(500);
    const POLL: Duration = Duration::from_millis(5);

    let before = std::fs::read_to_string("/proc/self/cgroup").ok();
    let pid = std::process::id().to_string();
    let unit = format!("pyttyd-holder-{session_id}.scope");
    let desc = format!("pyttyd session {session_id}");

    let started = Command::new("busctl")
        .args([
            "--user",
            "call",
            "org.freedesktop.systemd1",
            "/org/freedesktop/systemd1",
            "org.freedesktop.systemd1.Manager",
            "StartTransientUnit",
            "ssa(sv)a(sa(sv))",
            &unit,
            "fail",
            "4",
            "PIDs",
            "au",
            "1",
            &pid,
            "Description",
            "s",
            &desc,
            "CollectMode",
            "s",
            "inactive-or-failed",
            "Slice",
            "s",
            SLICE,
            "0",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();

    let Ok(mut busctl) = started else {
        return;
    };
    let deadline = Instant::now() + WAIT;
    while std::fs::read_to_string("/proc/self/cgroup").ok() == before && Instant::now() < deadline {
        if busctl
            .try_wait()
            .is_ok_and(|s| s.is_some_and(|st| !st.success()))
        {
            break;
        }
        std::thread::sleep(POLL);
    }
    let _ = busctl.kill();
    let _ = busctl.wait();
}

#[cfg(not(target_os = "linux"))]
pub fn enter_holder_scope(_session_id: &str) {}
