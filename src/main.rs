use std::ffi::OsString;
use std::process::ExitCode;

fn main() -> ExitCode {
    match std::env::args_os().skip(1).map(OsString::into_string).collect::<Result<Vec<_>, _>>() {
        Ok(args) => deadbeat::cli::main(&args),
        Err(arg) => {
            eprintln!("deadbeat: {} is not UTF-8", arg.display());
            ExitCode::FAILURE
        }
    }
}
