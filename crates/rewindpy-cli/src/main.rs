use clap::Parser;
use rewind_cli_common::cli::RewindCli;
use rewind_cli_common::commands::run_cli;
use rewindpy_cli::{PythonBackend, PythonCliExtra};

fn main() {
    let cli = RewindCli::<PythonCliExtra>::parse();
    let backend = PythonBackend {
        extra: cli.extra.clone(),
    };
    let code = run_cli(cli, &backend);
    std::process::exit(code);
}
