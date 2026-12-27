//! With administrator rights nothing of the environment of the user reaches a session.
#![cfg(windows)]

use std::process::Command;

/// Runs itself again, with variables that a program of the user could have set.
#[test]
fn the_environment_of_the_user_is_dropped() {
    if !tyttyy::elevated::is_elevated() {
        return;
    }
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "cleaned", "--nocapture"])
        .env("COMPLUS_Version", "evil")
        .env("APPDOMAIN_MANAGER_ASM", "evil")
        .env("COR_PROFILER_PATH", "evil")
        .env("ANY_OTHER", "evil")
        .env("PATH", r"C:\evil")
        .env("ProgramFiles", r"C:\evil")
        .env("SystemRoot", std::env::var_os("SystemRoot").unwrap())
        .env("windir", r"C:\evil")
        .env("USERPROFILE", r"C:\evil")
        .env("PSModulePath", r"C:\evil")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
}

#[test]
#[ignore = "started by the test above"]
fn cleaned() {
    // Set here and not by the test above: a program may not start with a wrong SystemRoot.
    for key in ["SystemRoot", "SystemDrive"] {
        // SAFETY: always sound on Windows.
        unsafe { std::env::set_var(key, r"C:\evil") };
    }
    tyttyy::elevated::clean_environment().unwrap();
    for (key, value) in std::env::vars_os() {
        println!("{key:?}={value:?}");
        assert!(!value.to_string_lossy().contains("evil"), "{key:?}");
    }
    for key in [
        "PATH",
        "SystemRoot",
        "ProgramFiles",
        "ComSpec",
        "TEMP",
        "USERPROFILE",
    ] {
        assert!(std::env::var_os(key).is_some(), "{key}");
    }
    assert_ne!(std::env::var("USERNAME").unwrap(), "SYSTEM");
    // PowerShell adds the folder of the user to most values of PSModulePath.
    let shell = tyttyy::conpty::default_shell();
    let output = Command::new(shell)
        .args(["-NoProfile", "-Command", "$env:PSModulePath"])
        .output()
        .unwrap();
    let modules = String::from_utf8_lossy(&output.stdout).to_lowercase();
    assert!(modules.contains(r"system32\windowspowershell"), "{modules}");
    let home = std::env::var("USERPROFILE").unwrap().to_lowercase();
    assert!(
        !modules.contains("documents") && !modules.contains(&home),
        "{modules}"
    );
}
