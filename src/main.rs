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

/// The commands of the command line, such as `list` and `attach`, are not ported yet.
#[cfg(windows)]
fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // Before anything else, and for each verb: `serve` can also come from SSH.
    if tyttyy::elevated::is_elevated()
        && let Err(err) = tyttyy::elevated::clean_environment()
    {
        eprintln!("tyttyy: cannot clean the environment: {err}");
        return ExitCode::FAILURE;
    }
    let result = match args.split_first() {
        Some((verb, rest)) if verb == "__holder" => tyttyy::holder::run_from_args(rest.to_vec()),
        Some((verb, rest)) if verb == "serve" => tyttyy::front::serve_from_args(rest.to_vec()),
        Some((verb, rest)) if verb == "listen" => tyttyy::listen::run_from_args(rest.to_vec()),
        Some((verb, [])) if verb == "--version" => {
            println!("tyttyy {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        _ => Err("only `serve` and `listen` run on Windows yet".to_owned()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("tyttyy: {err}");
            ExitCode::FAILURE
        }
    }
}
