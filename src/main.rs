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
        Some((verb, [])) if verb == "serve" => tyttyy::paths::state_dir()
            .and_then(|dir| tyttyy::front::run_serve(dir, false))
            .map_err(|err| err.to_string()),
        Some((verb, [])) if verb == "--version" => {
            println!("tyttyy {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        _ => Err("only `serve` runs on Windows yet".to_owned()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("tyttyy: {err}");
            ExitCode::FAILURE
        }
    }
}
