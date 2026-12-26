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

/// The front and its commands are not ported yet.
#[cfg(windows)]
fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.split_first() {
        Some((verb, rest)) if verb == "__holder" => tyttyy::holder::run_from_args(rest.to_vec()),
        _ => Err("only holders run on Windows yet".to_owned()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("tyttyy: {err}");
            ExitCode::FAILURE
        }
    }
}
