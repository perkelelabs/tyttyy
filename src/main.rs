use std::process::ExitCode;

#[cfg(unix)]
fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match tyttyy::cli::run(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("tyttyy: {err}");
            ExitCode::FAILURE
        }
    }
}

/// The sessions are not ported yet, only the pseudo console (`conpty`).
#[cfg(windows)]
fn main() -> ExitCode {
    eprintln!("tyttyy: sessions do not run on Windows yet");
    ExitCode::FAILURE
}
