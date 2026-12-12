use std::env;
use std::process::ExitCode;

mod cli;

use cli::{Subcommand, launch};

fn main() -> ExitCode {
    let args: Vec<String> = env::args().collect();
    let subcommand = Subcommand::from_args(&args);
    if pithos::browser::install_signal_handlers().is_err() {
        eprintln!("pithos: cannot install signal cleanup handlers");
        return ExitCode::from(1);
    }
    let result = launch(subcommand);
    pithos::browser::signal_exit()
        .map(ExitCode::from)
        .unwrap_or(result)
}
