use anyhow::{bail, Result};
use clap::{Args, Parser, Subcommand, ValueEnum};
use rewind_core::schema::StrategyKind;
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub enum CliStrategy {
    Pct,
    Random,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub enum CliGranularity {
    Full,
    Sync,
}

impl CliGranularity {
    pub fn as_str(self) -> &'static str {
        match self {
            CliGranularity::Full => "full",
            CliGranularity::Sync => "sync",
        }
    }
}

impl From<CliStrategy> for StrategyKind {
    fn from(v: CliStrategy) -> Self {
        match v {
            CliStrategy::Pct => StrategyKind::Pct,
            CliStrategy::Random => StrategyKind::Random,
        }
    }
}

#[derive(Debug, Parser)]
#[command(version, about = "Deterministic concurrency scheduler and replay debugger")]
pub struct RewindCli<E: Args> {
    #[command(flatten)]
    pub extra: E,

    #[command(subcommand)]
    pub command: CliCommand,
}

#[derive(Debug, Subcommand)]
pub enum CliCommand {
    /// Run multiple deterministic schedules and analyze any failure.
    Check(CheckArgs),
    /// Replay a recorded run and verify exact eventHash parity.
    Replay(ReplayArgs),
    /// Replay a recorded run up to a step, then explore a new schedule from there.
    Fork(ForkArgs),
    /// Inspect canonical events recorded for a run.
    Events(EventsArgs),
    /// List recorded runs in the store.
    Ls(LsArgs),
}

#[derive(Clone, Debug, Args)]
pub struct CheckArgs {
    #[arg(long, default_value_t = 50, value_name = "N")]
    pub seeds: u64,

    #[arg(long, default_value_t = 0, env = "REWIND_SEED", value_name = "U64")]
    pub seed: u64,

    #[arg(long, value_enum, default_value_t = CliStrategy::Pct, env = "REWIND_STRATEGY")]
    pub strategy: CliStrategy,

    #[arg(long, default_value_t = 3, env = "REWIND_DEPTH", value_name = "U32")]
    pub depth: u32,

    #[arg(long, default_value_t = 100_000, value_name = "U64")]
    pub max_steps: u64,

    #[arg(long, default_value = "30s", value_name = "DUR")]
    pub timeout_virtual: String,

    #[arg(long, value_enum, default_value_t = CliGranularity::Full, env = "REWIND_GRANULARITY")]
    pub granularity: CliGranularity,

    #[arg(long, default_value_t = 1, value_name = "K")]
    pub keep_passing: usize,

    #[arg(long, value_name = "N")]
    pub jobs: Option<usize>,

    #[arg(long)]
    pub debug: bool,

    #[arg(long, value_name = "PATH")]
    pub store: Option<PathBuf>,

    #[arg(long)]
    pub json: bool,

    #[arg(long, value_name = "PATH")]
    pub junit_xml: Option<PathBuf>,

    #[arg(long)]
    pub no_analyze: bool,

    #[arg(long)]
    pub detect_external_io: bool,

    #[arg(long)]
    pub fail_on_external_io: bool,

    #[arg(long, value_delimiter = ',', value_name = "MODES")]
    pub fault_inject: Vec<String>,

    #[arg(trailing_var_arg = true, allow_hyphen_values = true, value_name = "TARGET")]
    pub target: Vec<String>,
}

#[derive(Clone, Debug, Args)]
pub struct ReplayArgs {
    pub run_id: String,

    #[arg(long, value_name = "PATH")]
    pub store: Option<PathBuf>,

    #[arg(long)]
    pub debug: bool,

    #[arg(long, value_name = "U64")]
    pub max_steps: Option<u64>,

    #[arg(long, value_name = "DUR")]
    pub timeout_virtual: Option<String>,

    #[arg(long, value_enum)]
    pub granularity: Option<CliGranularity>,

    #[arg(long)]
    pub json: bool,
}

#[derive(Clone, Debug, Args)]
pub struct ForkArgs {
    pub run_id: String,

    /// Optional positional step (`fork <RUN_ID> <STEP> --seed <X>`).
    #[arg(value_name = "STEP")]
    pub step_pos: Option<u64>,

    /// Step to fork from (`fork <RUN_ID> --from <STEP> --seed <X>`).
    #[arg(long = "from", value_name = "STEP")]
    pub from_flag: Option<u64>,

    #[arg(long, value_name = "U64")]
    pub seed: Option<u64>,

    #[arg(long, value_enum)]
    pub strategy: Option<CliStrategy>,

    #[arg(long, value_name = "U32")]
    pub depth: Option<u32>,

    #[arg(long, value_name = "U64")]
    pub max_steps: Option<u64>,

    #[arg(long, value_name = "DUR")]
    pub timeout_virtual: Option<String>,

    #[arg(long, value_enum)]
    pub granularity: Option<CliGranularity>,

    #[arg(long)]
    pub debug: bool,

    #[arg(long, value_name = "PATH")]
    pub store: Option<PathBuf>,

    #[arg(long)]
    pub json: bool,
}

impl ForkArgs {
    pub fn resolve_from_step(&self) -> Result<u64> {
        match (self.step_pos, self.from_flag) {
            (Some(a), Some(b)) if a != b => {
                bail!("conflicting fork steps: positional {a} and --from {b}")
            }
            (Some(a), _) => Ok(a),
            (None, Some(b)) => Ok(b),
            (None, None) => bail!("fork requires <STEP> or --from <STEP>"),
        }
    }
}

#[derive(Clone, Debug, Args)]
pub struct EventsArgs {
    pub run_id: String,

    #[arg(long, value_name = "STEP")]
    pub from: Option<u64>,

    #[arg(long, value_name = "STEP")]
    pub to: Option<u64>,

    #[arg(long, visible_alias = "tid", value_name = "TID")]
    pub thread: Option<String>,

    #[arg(long, value_name = "KIND")]
    pub kind: Option<String>,

    #[arg(long)]
    pub json: bool,

    #[arg(long, value_name = "PATH")]
    pub store: Option<PathBuf>,
}

#[derive(Clone, Debug, Args)]
pub struct LsArgs {
    #[arg(long, value_name = "STATUS")]
    pub status: Option<String>,

    #[arg(long, value_name = "SUBSTR")]
    pub target: Option<String>,

    #[arg(long, default_value_t = 50, value_name = "N")]
    pub limit: usize,

    #[arg(long)]
    pub json: bool,

    #[arg(long, value_name = "PATH")]
    pub store: Option<PathBuf>,
}

pub fn parse_duration_ns(input: &str) -> Result<u64> {
    let s = input.trim();
    if s.is_empty() {
        bail!("empty duration string");
    }

    let split_idx = s
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(s.len());
    let (num_str, unit) = s.split_at(split_idx);
    if num_str.is_empty() {
        bail!("invalid duration '{input}': missing numeric prefix");
    }
    let val: u64 = num_str
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid duration number in '{input}'"))?;

    let mult: u64 = match unit.trim() {
        "" | "s" => 1_000_000_000,
        "ns" => 1,
        "us" => 1_000,
        "ms" => 1_000_000,
        "m" => 60 * 1_000_000_000,
        "h" => 3600 * 1_000_000_000,
        other => bail!("unsupported duration unit '{other}' in '{input}' (expected ns, us, ms, s, m, h)"),
    };

    val.checked_mul(mult)
        .ok_or_else(|| anyhow::anyhow!("duration overflow in '{input}'"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Debug, Args)]
    struct EmptyExtra {}

    #[test]
    fn parse_duration_units() {
        assert_eq!(parse_duration_ns("30s").unwrap(), 30_000_000_000);
        assert_eq!(parse_duration_ns("500ms").unwrap(), 500_000_000);
        assert_eq!(parse_duration_ns("250us").unwrap(), 250_000);
        assert_eq!(parse_duration_ns("42ns").unwrap(), 42);
        assert_eq!(parse_duration_ns("2m").unwrap(), 120_000_000_000);
        assert_eq!(parse_duration_ns("1h").unwrap(), 3_600_000_000_000);
        assert_eq!(parse_duration_ns("10").unwrap(), 10_000_000_000);
        assert!(parse_duration_ns("abc").is_err());
        assert!(parse_duration_ns("10d").is_err());
    }

    #[test]
    fn fork_supports_both_positional_and_from_flag() {
        let cli1 = RewindCli::<EmptyExtra>::try_parse_from([
            "rewindpy", "fork", "a1b2c3d4", "15", "--seed", "7",
        ])
        .unwrap();
        match cli1.command {
            CliCommand::Fork(f) => {
                assert_eq!(f.run_id, "a1b2c3d4");
                assert_eq!(f.resolve_from_step().unwrap(), 15);
                assert_eq!(f.seed, Some(7));
            }
            _ => panic!("expected fork"),
        }

        let cli2 = RewindCli::<EmptyExtra>::try_parse_from([
            "rewindpy", "fork", "a1b2c3d4", "--from", "15", "--seed", "7",
        ])
        .unwrap();
        match cli2.command {
            CliCommand::Fork(f) => {
                assert_eq!(f.run_id, "a1b2c3d4");
                assert_eq!(f.resolve_from_step().unwrap(), 15);
                assert_eq!(f.seed, Some(7));
            }
            _ => panic!("expected fork"),
        }
    }

    #[test]
    fn check_parses_keep_passing_and_trailing_targets() {
        let cli1 = RewindCli::<EmptyExtra>::try_parse_from([
            "rewindpy",
            "check",
            "--seeds",
            "20",
            "--keep-passing",
            "3",
            "--",
            "tests/test_counter.py::test_buggy",
        ])
        .unwrap();
        match cli1.command {
            CliCommand::Check(c) => {
                assert_eq!(c.seeds, 20);
                assert_eq!(c.keep_passing, 3);
                assert_eq!(c.target, vec!["tests/test_counter.py::test_buggy"]);
            }
            _ => panic!("expected check"),
        }

        let cli2 = RewindCli::<EmptyExtra>::try_parse_from([
            "rewindpy",
            "check",
            "tests/test_counter.py",
        ])
        .unwrap();
        match cli2.command {
            CliCommand::Check(c) => {
                assert_eq!(c.seeds, 50);
                assert_eq!(c.keep_passing, 1);
                assert!(!c.detect_external_io);
                assert!(!c.fail_on_external_io);
                assert!(c.fault_inject.is_empty());
                assert_eq!(c.target, vec!["tests/test_counter.py"]);
            }
            _ => panic!("expected check"),
        }
    }

    #[test]
    fn check_parses_external_io_and_fault_inject_flags() {
        let cli = RewindCli::<EmptyExtra>::try_parse_from([
            "rewindpy",
            "check",
            "--detect-external-io",
            "--fail-on-external-io",
            "--fault-inject",
            "net-error,proc-latency",
            "--",
            "tests/test_net.py::test_fetch",
        ])
        .unwrap();
        match cli.command {
            CliCommand::Check(c) => {
                assert!(c.detect_external_io);
                assert!(c.fail_on_external_io);
                assert_eq!(
                    c.fault_inject,
                    vec!["net-error".to_string(), "proc-latency".to_string()]
                );
                assert_eq!(c.target, vec!["tests/test_net.py::test_fetch"]);
            }
            _ => panic!("expected check"),
        }
    }

    #[test]
    fn check_replay_and_fork_parse_granularity_flag() {
        let cli_check = RewindCli::<EmptyExtra>::try_parse_from([
            "rewindjvm",
            "check",
            "--granularity",
            "sync",
            "--",
            "SampleTest",
        ])
        .unwrap();
        match cli_check.command {
            CliCommand::Check(c) => assert_eq!(c.granularity, CliGranularity::Sync),
            _ => panic!("expected check"),
        }

        let cli_default = RewindCli::<EmptyExtra>::try_parse_from([
            "rewindjvm",
            "check",
            "--",
            "SampleTest",
        ])
        .unwrap();
        match cli_default.command {
            CliCommand::Check(c) => assert_eq!(c.granularity, CliGranularity::Full),
            _ => panic!("expected check"),
        }

        let cli_replay = RewindCli::<EmptyExtra>::try_parse_from([
            "rewindjvm",
            "replay",
            "run123",
            "--granularity",
            "sync",
        ])
        .unwrap();
        match cli_replay.command {
            CliCommand::Replay(r) => assert_eq!(r.granularity, Some(CliGranularity::Sync)),
            _ => panic!("expected replay"),
        }

        let cli_fork = RewindCli::<EmptyExtra>::try_parse_from([
            "rewindjvm",
            "fork",
            "run123",
            "10",
            "--granularity",
            "full",
        ])
        .unwrap();
        match cli_fork.command {
            CliCommand::Fork(f) => assert_eq!(f.granularity, Some(CliGranularity::Full)),
            _ => panic!("expected fork"),
        }
    }
}
