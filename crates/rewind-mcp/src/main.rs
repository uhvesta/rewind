#![recursion_limit = "256"]

mod protocol;
mod server;
mod supervise;
mod tools;
mod validate;

use std::path::PathBuf;

#[derive(Debug, Eq, PartialEq)]
enum CliAction {
    Help,
    Version,
    Serve { workspace_root: Option<PathBuf> },
}

fn help_text() -> String {
    format!(
        "rewind-mcp {}\n\
         MCP stdio server for Rewind.\n\n\
         USAGE:\n\
         \trewind-mcp [OPTIONS]\n\n\
         OPTIONS:\n\
         \t--workspace-root <PATH>   Confine working_dir, project_dir, and store paths to <PATH>\n\
         \t                          (overrides REWIND_MCP_WORKSPACE_ROOT)\n\
         \t-h, --help                Print help information\n\
         \t-V, --version             Print version information\n",
        env!("CARGO_PKG_VERSION")
    )
}

fn version_text() -> String {
    format!("rewind-mcp {}", env!("CARGO_PKG_VERSION"))
}

fn validate_workspace_root_arg(val: &str) -> Result<PathBuf, String> {
    let trimmed = val.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') {
        return Err(
            "invalid value for --workspace-root: expected a directory path (run with --help)"
                .to_string(),
        );
    }
    Ok(PathBuf::from(val))
}

fn parse_cli_args<I, S>(args: I) -> Result<CliAction, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut it = args.into_iter();
    let _bin = it.next();
    let mut workspace_root: Option<PathBuf> = None;

    while let Some(arg) = it.next() {
        let arg = arg.as_ref();
        match arg {
            "-h" | "--help" => return Ok(CliAction::Help),
            "-V" | "--version" => return Ok(CliAction::Version),
            "--workspace-root" => {
                let Some(val) = it.next() else {
                    return Err(
                        "missing path after --workspace-root (run with --help)".to_string(),
                    );
                };
                workspace_root = Some(validate_workspace_root_arg(val.as_ref())?);
            }
            _ if arg.starts_with("--workspace-root=") => {
                let val = &arg["--workspace-root=".len()..];
                workspace_root = Some(validate_workspace_root_arg(val)?);
            }
            _ if arg.starts_with('-') => {
                return Err(format!(
                    "unknown option '{arg}' (run with --help for usage)"
                ));
            }
            _ => {
                return Err(format!(
                    "unexpected positional argument '{arg}' (run with --help for usage)"
                ));
            }
        }
    }

    Ok(CliAction::Serve { workspace_root })
}

fn main() {
    match parse_cli_args(std::env::args()) {
        Ok(CliAction::Help) => {
            print!("{}", help_text());
        }
        Ok(CliAction::Version) => {
            println!("{}", version_text());
        }
        Ok(CliAction::Serve { workspace_root }) => {
            if let Some(root) = workspace_root {
                if let Err(err) = tools::set_workspace_root(root) {
                    eprintln!("rewind-mcp: {err}");
                    std::process::exit(2);
                }
            }
            server::serve(std::io::stdin(), std::io::BufWriter::new(std::io::stdout()));
        }
        Err(err) => {
            eprintln!("rewind-mcp: {err}");
            std::process::exit(2);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_help_and_version_flags() {
        assert_eq!(parse_cli_args(["rewind-mcp", "--help"]), Ok(CliAction::Help));
        assert_eq!(parse_cli_args(["rewind-mcp", "-h"]), Ok(CliAction::Help));
        assert_eq!(
            parse_cli_args(["rewind-mcp", "--version"]),
            Ok(CliAction::Version)
        );
        assert_eq!(
            parse_cli_args(["rewind-mcp", "-V"]),
            Ok(CliAction::Version)
        );
        assert!(help_text().contains("--workspace-root"));
        assert!(version_text().contains(env!("CARGO_PKG_VERSION")));
    }

    #[test]
    fn parses_workspace_root_and_default_serve() {
        assert_eq!(
            parse_cli_args(["rewind-mcp"]),
            Ok(CliAction::Serve {
                workspace_root: None
            })
        );
        assert_eq!(
            parse_cli_args(["rewind-mcp", "--workspace-root", "/tmp"]),
            Ok(CliAction::Serve {
                workspace_root: Some(PathBuf::from("/tmp"))
            })
        );
        assert_eq!(
            parse_cli_args(["rewind-mcp", "--workspace-root=/tmp"]),
            Ok(CliAction::Serve {
                workspace_root: Some(PathBuf::from("/tmp"))
            })
        );
    }

    #[test]
    fn rejects_missing_workspace_root_and_unknown_flags() {
        let missing = parse_cli_args(["rewind-mcp", "--workspace-root"]).unwrap_err();
        assert!(missing.contains("--workspace-root"), "{missing}");
        assert!(missing.contains("--help"), "{missing}");

        let empty = parse_cli_args(["rewind-mcp", "--workspace-root="]).unwrap_err();
        assert!(empty.contains("--workspace-root"), "{empty}");
        assert!(empty.contains("--help"), "{empty}");

        let dash_val = parse_cli_args(["rewind-mcp", "--workspace-root", "-foo"]).unwrap_err();
        assert!(dash_val.contains("--workspace-root"), "{dash_val}");
        assert!(dash_val.contains("--help"), "{dash_val}");

        let unknown = parse_cli_args(["rewind-mcp", "--unknown"]).unwrap_err();
        assert!(unknown.contains("--unknown"), "{unknown}");
        assert!(unknown.contains("--help"), "{unknown}");

        let positional = parse_cli_args(["rewind-mcp", "extra"]).unwrap_err();
        assert!(positional.contains("extra"), "{positional}");
        assert!(positional.contains("--help"), "{positional}");
    }
}
