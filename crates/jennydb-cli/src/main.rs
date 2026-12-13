//! The `jennydb` binary: the command line of `jennydb-cli`, as a program.

use std::process::ExitCode;

fn main() -> ExitCode {
    ExitCode::from(jennydb_cli::run_cli(std::env::args_os()))
}
