use clap::Parser;
use rewind_cli_common::cli::RewindCli;
use rewind_cli_common::commands::run_cli;
use rewindjvm_cli::{JvmBackend, JvmCliExtra};

fn main() {
    let cli = RewindCli::<JvmCliExtra>::parse();
    let backend = JvmBackend {
        extra: cli.extra.clone(),
    };
    let code = run_cli(cli, &backend);
    std::process::exit(code);
}
