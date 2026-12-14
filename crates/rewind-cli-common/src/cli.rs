use anyhow::{bail, Result};
use clap::{Args, Parser, Subcommand, ValueEnum};
use rewind_core::fault_spec::{parse_fault_spec_args, FaultRule};
use rewind_core::schema::{ClockEpoch, PerturbationConfig, StrategyKind, UnmanagedPolicy};
use rewind_core::snapshot::{SnapshotMode, SnapshotRunConfig};
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub enum CliStrategy {
    Pct,
    Random,
    #[value(name = "wakeup")]
    Wakeup,
    #[value(name = "pct-sync", alias = "pct_sync")]
    PctSync,
    Conflict,
    #[value(name = "surgical")]
    Surgical,
    /// Not implemented by any worker; parsed only so the rejection error is tailored.
    #[value(name = "pos", hide = true)]
    Pos,
    Starve,
    #[value(name = "exhaustive")]
    Exhaustive,
    /// Not implemented by any worker; parsed only so the rejection error is tailored.
    #[value(name = "trust", hide = true)]
    Trust,
    #[value(name = "guided")]
    Guided,
    #[value(name = "all")]
    All,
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
            CliStrategy::Pct | CliStrategy::All => StrategyKind::Pct,
            CliStrategy::Random => StrategyKind::Random,
            CliStrategy::Wakeup => StrategyKind::Wakeup,
            CliStrategy::PctSync => StrategyKind::PctSync,
            CliStrategy::Conflict => StrategyKind::Conflict,
            CliStrategy::Surgical => StrategyKind::Surgical,
            CliStrategy::Starve => StrategyKind::Starve,
            CliStrategy::Exhaustive => StrategyKind::Exhaustive,
            CliStrategy::Guided => StrategyKind::Guided,
            // Never alias an unimplemented strategy to one that is implemented: every entry point
            // calls `validate_cli_strategy` first, so reaching this arm is a programming error.
            CliStrategy::Pos | CliStrategy::Trust => {
                panic!("{}", unimplemented_strategy_message(v).unwrap_or_default())
            }
        }
    }
}

/// Error text for a strategy name no worker implements, or `None` when `strategy` runs as named.
fn unimplemented_strategy_message(strategy: CliStrategy) -> Option<String> {
    match strategy {
        CliStrategy::Trust => Some(
            "--strategy trust is not supported: TruSt DPOR is not implemented by any worker (the JVM and Python \
             workers have no reads-from/revisit exploration). Earlier builds silently ran `--strategy exhaustive` \
             (bounded preemption BFS) under this name; pass `--strategy exhaustive --max-preemptions K` to run that \
             explicitly."
                .to_string(),
        ),
        CliStrategy::Pos => Some(
            "--strategy pos is not supported: Partial Order Sampling is not implemented by the workers yet; \
             `--strategy pos` previously ran `conflict`. Pass `--strategy conflict` (or `pct`) to run that \
             explicitly."
                .to_string(),
        ),
        _ => None,
    }
}

/// `true` when `--<arg>` of subcommand `subcommand` was typed on the command line (not a default).
pub fn subcommand_arg_from_command_line(
    matches: &clap::ArgMatches,
    subcommand: &str,
    arg: &str,
) -> bool {
    matches
        .subcommand_matches(subcommand)
        .and_then(|m| m.value_source(arg))
        .is_some_and(|src| src == clap::parser::ValueSource::CommandLine)
}

/// Format an actionable error message when an unknown flag appears before `--`.
pub fn format_unknown_flag_error(tok: &str) -> String {
    format!("unknown flag '{tok}'; pass target arguments after '--'")
}

/// Recursively set `allow_hyphen_values(false)` on every positional `trailing_var_arg` argument
/// across `cmd` and its subcommands so flag-like tokens before `--` are rejected as unknown flags.
pub fn harden_trailing_target_args(cmd: &mut clap::Command) {
    let trailing_ids: Vec<String> = cmd
        .get_arguments()
        .filter(|arg| arg.is_positional() && arg.is_trailing_var_arg_set())
        .map(|arg| arg.get_id().as_str().to_string())
        .collect();
    for id in trailing_ids {
        *cmd = std::mem::take(cmd).mut_arg(id, |a| a.allow_hyphen_values(false));
    }
    for sub in cmd.get_subcommands_mut() {
        harden_trailing_target_args(sub);
    }
}

/// Return `true` when raw CLI arguments request `--json` before `--`.
pub fn raw_args_request_json<S: AsRef<std::ffi::OsStr>>(raw_args: &[S]) -> bool {
    let pre_end = raw_args
        .iter()
        .position(|a| a.as_ref() == std::ffi::OsStr::new("--"))
        .unwrap_or(raw_args.len());
    raw_args[..pre_end]
        .iter()
        .any(|a| a.as_ref() == std::ffi::OsStr::new("--json"))
}

/// Format structured JSON CLI error payload (`{"error": {"kind", "message"}, "next": []}`).
pub fn format_json_cli_error(exit_code: i32, message: &str) -> Option<String> {
    let kind = if exit_code == 2 { "usage_error" } else { "error" };
    serde_json::to_string_pretty(&serde_json::json!({
        "error": {
            "kind": kind,
            "message": message.trim_end(),
        },
        "next": [],
    }))
    .ok()
}

/// Inspect matched values of any positional `trailing_var_arg` argument on the active subcommand
/// that appeared before `--`, returning the first flag-like token (excluding bare `"-"` and `"--"`).
pub fn find_unknown_flag_before_dashdash<S: AsRef<std::ffi::OsStr>>(
    cmd: &clap::Command,
    matches: &clap::ArgMatches,
    raw_args: &[S],
) -> Option<String> {
    let mut cur_cmd = cmd;
    let mut cur_matches = matches;
    while let Some((sub_name, sub_matches)) = cur_matches.subcommand() {
        if let Some(sub_cmd) = cur_cmd.find_subcommand(sub_name) {
            cur_cmd = sub_cmd;
            cur_matches = sub_matches;
        } else {
            break;
        }
    }

    let dashdash_pos = raw_args
        .iter()
        .position(|a| a.as_ref() == std::ffi::OsStr::new("--"));
    let after_dashdash_count = dashdash_pos
        .map(|pos| raw_args.len().saturating_sub(pos + 1))
        .unwrap_or(0);

    for arg in cur_cmd.get_arguments() {
        if !(arg.is_positional() && arg.is_trailing_var_arg_set()) {
            continue;
        }
        let Some(raw_vals) = cur_matches.get_raw(arg.get_id().as_str()) else {
            continue;
        };
        let vals: Vec<String> = raw_vals
            .map(|v| v.to_string_lossy().into_owned())
            .collect();
        let pre_count = vals.len().saturating_sub(after_dashdash_count);
        if let Some(tok) = vals[..pre_count]
            .iter()
            .find(|tok| tok.starts_with('-') && tok.as_str() != "-" && tok.as_str() != "--")
        {
            return Some(tok.clone());
        }
    }

    None
}

impl<E: Args> RewindCli<E> {
    /// Parse arbitrary OS arguments without panicking on non-UTF-8 paths, returning either
    /// the parsed CLI or `(exit_code, formatted_message, is_stdout)`.
    pub fn try_parse_from_os_args<I, T>(
        args: I,
    ) -> std::result::Result<Self, (i32, String, bool)>
    where
        I: IntoIterator<Item = T>,
        T: Into<std::ffi::OsString>,
    {
        use clap::{CommandFactory, FromArgMatches};
        let raw_args: Vec<std::ffi::OsString> = args.into_iter().map(Into::into).collect();
        let mut cmd = Self::command();
        let matches = match cmd.clone().try_get_matches_from(&raw_args) {
            Ok(m) => m,
            Err(err) => {
                let is_stdout = matches!(
                    err.kind(),
                    clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
                );
                let formatted = err.render().to_string();
                return Err((err.exit_code(), formatted, is_stdout));
            }
        };
        if let Some(tok) = find_unknown_flag_before_dashdash(&cmd, &matches, &raw_args) {
            return Err((
                2,
                format!("error: {}\n", format_unknown_flag_error(&tok)),
                false,
            ));
        }
        let mut cli = Self::from_arg_matches(&matches).map_err(|e| {
            let code = e.exit_code();
            let formatted = e.format(&mut cmd).to_string();
            (code, formatted, false)
        })?;
        if let CliCommand::Check(c) = &mut cli.command {
            c.apply_seeds_source(subcommand_arg_from_command_line(&matches, "check", "seeds"));
        }
        Ok(cli)
    }

    /// Parse `std::env::args_os`, emit JSON error payloads when `--json` is passed, and apply
    /// defaults that depend on which flags were typed.
    pub fn parse_with_arg_sources() -> Self {
        let raw_args: Vec<std::ffi::OsString> = std::env::args_os().collect();
        let json_mode = raw_args_request_json(&raw_args);
        match Self::try_parse_from_os_args(raw_args) {
            Ok(cli) => cli,
            Err((exit_code, msg, is_stdout)) => {
                if is_stdout {
                    print!("{msg}");
                } else {
                    if json_mode {
                        if let Some(json_str) = format_json_cli_error(exit_code, &msg) {
                            println!("{json_str}");
                        }
                    }
                    eprint!("{msg}");
                }
                std::process::exit(exit_code);
            }
        }
    }
}

/// Reject strategy names that no worker implements (`pos`, `trust`) instead of aliasing them.
pub fn reject_unimplemented_strategy(strategy: CliStrategy) -> Result<()> {
    match unimplemented_strategy_message(strategy) {
        Some(msg) => bail!("{msg}"),
        None => Ok(()),
    }
}

/// Validate a user-selected strategy before any run starts: unimplemented names are rejected and
/// `surgical` requires a target set (`--target-bci-set`, or `REWIND_TARGET_BCI_SET` which both
/// workers read), because with an empty target set the surgical scheduler never parks a
/// thread at a breakpoint window and degenerates to plain PCT while being labelled `surgical`.
pub fn validate_cli_strategy(strategy: CliStrategy, target_bci_set: Option<&str>) -> Result<()> {
    reject_unimplemented_strategy(strategy)?;
    if strategy == CliStrategy::Surgical {
        let has_flag = target_bci_set.is_some_and(|s| !s.trim().is_empty());
        let has_env = std::env::var("REWIND_TARGET_BCI_SET").is_ok_and(|s| !s.trim().is_empty());
        if !has_flag && !has_env {
            bail!(
                "--strategy surgical requires --target-bci-set <PATH_OR_JSON> (for JVM: `rewind inspect slice \
                 --output-bci-set target-bci.json`, inline JSON, or `Class#method#desc@bci:ROLE`; for Python: \
                 `file.py:line@offset`) or REWIND_TARGET_BCI_SET: with an empty target set the surgical \
                 scheduler has no breakpoint window to park a thread at and behaves like plain `pct`. \
                 Use `--strategy pct` or `--strategy conflict` when you have no target set."
            );
        }
    }
    Ok(())
}

/// CLI value enum for virtual-clock epoch presets.
#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
#[value(rename_all = "snake_case")]
pub enum CliClockEpoch {
    Midnight,
    #[value(alias = "leap-day")]
    LeapDay,
    Y2038,
    Dst,
}

impl From<CliClockEpoch> for ClockEpoch {
    fn from(v: CliClockEpoch) -> Self {
        match v {
            CliClockEpoch::Midnight => ClockEpoch::Midnight,
            CliClockEpoch::LeapDay => ClockEpoch::LeapDay,
            CliClockEpoch::Y2038 => ClockEpoch::Y2038,
            CliClockEpoch::Dst => ClockEpoch::Dst,
        }
    }
}

/// CLI value enum for unmanaged-thread handling policy.
#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
#[value(rename_all = "snake_case")]
pub enum CliUnmanagedPolicy {
    Adopt,
    Ignore,
    Fail,
}

impl From<CliUnmanagedPolicy> for UnmanagedPolicy {
    fn from(v: CliUnmanagedPolicy) -> Self {
        match v {
            CliUnmanagedPolicy::Adopt => UnmanagedPolicy::Adopt,
            CliUnmanagedPolicy::Ignore => UnmanagedPolicy::Ignore,
            CliUnmanagedPolicy::Fail => UnmanagedPolicy::Fail,
        }
    }
}

/// CLI keypoint snapshot acceleration mode.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, ValueEnum)]
pub enum CliSnapshotMode {
    #[default]
    None,
    Turbo,
    Criu,
    Vm,
}

impl From<CliSnapshotMode> for SnapshotMode {
    fn from(v: CliSnapshotMode) -> Self {
        match v {
            CliSnapshotMode::None => Self::None,
            CliSnapshotMode::Turbo => Self::Turbo,
            CliSnapshotMode::Criu => Self::Criu,
            CliSnapshotMode::Vm => Self::Vm,
        }
    }
}

/// Shared keypoint snapshot acceleration flags for `fork` and `fork-sweep`.
#[derive(Clone, Debug, Default, Args)]
pub struct SnapshotCliArgs {
    /// Snapshot acceleration mode: `none`, or `turbo` (in-process replay of the parent schedule prefix; no process image). `criu` and `vm` are not implemented and are refused.
    #[arg(long, value_enum, default_value_t = CliSnapshotMode::None)]
    pub snapshot_mode: CliSnapshotMode,

    /// Lima/vfkit/Colima VM instance name (used by `build check --vm-offline`; `--snapshot-mode criu|vm` are refused).
    #[arg(long, value_name = "NAME")]
    pub criu_vm: Option<String>,

    /// Minimum prefix step count before engaging keypoint snapshotting.
    #[arg(long, value_name = "N")]
    pub snapshot_threshold_steps: Option<u64>,
}

impl SnapshotCliArgs {
    /// Convert CLI snapshot arguments into [`SnapshotRunConfig`].
    pub fn to_run_config(&self) -> SnapshotRunConfig {
        let criu_vm = self
            .criu_vm
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        SnapshotRunConfig {
            mode: self.snapshot_mode.into(),
            criu_vm,
            threshold_steps: self.snapshot_threshold_steps,
            turbo_prefix_until_step: None,
            jdk_vendor: None,
            jdk_version: None,
        }
    }
}

/// Shared opt-in perturbation flags accepted by `rewindpy check` and `rewindjvm check`.
#[derive(Clone, Debug, Default, Args)]
pub struct PerturbationArgs {
    /// Inject deterministic virtual-clock chaos jumps.
    #[arg(long)]
    pub clock_chaos: bool,

    /// Start virtual clock near an edge-case epoch (`midnight`, `leap_day`, `y2038`, `dst`).
    /// On the JVM each run also forces one wall-clock crossing of that edge (monotonic time is
    /// unaffected); seeds vary which wall-clock read crosses (with k = seed % 5, read k+1 is the
    /// first one past the edge), and seeds with seed % 5 == 0 do not cross.
    #[arg(long, value_enum, value_name = "EPOCH")]
    pub clock_epoch: Option<CliClockEpoch>,

    /// Deterministically shuffle directory listing order (`os.listdir`, `File.list`, etc.).
    #[arg(long)]
    pub listdir_shuffle: bool,

    /// Enable hermetic filesystem tracking/isolation.
    #[arg(long)]
    pub hermetic_fs: bool,

    /// Fail runs that perform unhermetic filesystem writes outside isolated roots.
    #[arg(long)]
    pub fail_on_unhermetic_fs: bool,

    /// Clear parent environment variables and seed `USER`, `TZ`, `LANG`.
    #[arg(long)]
    pub scrub_env: bool,

    /// Trigger deterministic GC/finalization pressure at scheduling points.
    #[arg(long)]
    pub gc_chaos: bool,

    /// Deterministically shuffle test execution order using this seed.
    #[arg(long, value_name = "U64")]
    pub test_order_seed: Option<u64>,

    /// Check for cross-test mutable state leaks across repeated runs.
    #[arg(long)]
    pub check_state_leak: bool,

    /// Detect child subprocess spawning during test execution.
    #[arg(long)]
    pub detect_subprocess: bool,

    /// Detect potential lock-order inversion cycles across threads.
    #[arg(long)]
    pub detect_lock_cycles: bool,

    /// Detect unsynchronized conflicting memory accesses across threads.
    #[arg(long)]
    pub detect_races: bool,

    /// Check for unclosed/leaked resources at test end.
    #[arg(long)]
    pub check_resource_leaks: bool,

    /// Inject deterministic task/thread cancellation chaos (Python only).
    #[arg(long)]
    pub cancel_chaos: bool,

    /// Perturb RNG / entropy sources deterministically across seeds.
    #[arg(long)]
    pub seed_entropy: bool,

    /// Inject deterministic spurious wakeups on condition variables and wait/notify primitives.
    #[arg(long)]
    pub spurious_wakeups: bool,

    /// Perturb unsynchronized or volatile memory reads to expose stale-read visibility bugs.
    #[arg(long)]
    pub stale_reads: bool,

    /// Inject deterministic virtual-timeout expirations on timed waits, joins, and locks.
    #[arg(long)]
    pub timeout_chaos: bool,

    /// Inject deterministic thread interruptions at interruptible blocking points.
    #[arg(long)]
    pub interrupt_chaos: bool,

    /// Deterministically shuffle unordered collection iteration order across seeds.
    #[arg(long)]
    pub collection_shuffle: bool,

    /// Check for static/global mutable field mutations across test runs.
    #[arg(long)]
    pub check_static_mutation: bool,

    /// Detect leaked/unclosed network ports and sockets at test end.
    #[arg(long)]
    pub detect_port_leaks: bool,

    /// Detect check-then-act TOCTOU patterns on concurrent collections and state.
    #[arg(long)]
    pub detect_check_then_act: bool,

    /// Detect fragile assertions sensitive to ordering, timing, or formatting.
    #[arg(long)]
    pub detect_fragile_asserts: bool,

    /// Deterministically shuffle classpath/module discovery order across seeds.
    #[arg(long)]
    pub shuffle_classpath: bool,

    /// Advance virtual clock by this many nanoseconds per scheduling step.
    #[arg(long, value_name = "NS")]
    pub step_cost_ns: Option<u64>,

    /// Apply deterministic +/- percentage jitter to sleep durations.
    #[arg(long, value_name = "PCT")]
    pub sleep_jitter_pct: Option<u32>,

    /// Fail runs that encounter unmanaged blocking operations.
    #[arg(long)]
    pub fail_on_unmanaged: bool,

    /// Policy for handling unmanaged threads (`adopt`, `ignore`, `fail`).
    #[arg(long, value_enum, value_name = "POLICY")]
    pub unmanaged: Option<CliUnmanagedPolicy>,

    /// Path to JSON executor descriptor definitions for virtualizing thread pools.
    #[arg(long, value_name = "PATH")]
    pub executor_descriptors: Option<PathBuf>,

    /// Maximum artificial queue dispatch delay in milliseconds for executor/queue tasks.
    #[arg(long, alias = "queue-delay", value_name = "MS")]
    pub queue_delay_max_ms: Option<u64>,

    /// Deterministic fault-injection specification (JSON file path, inline JSON, or inline rule).
    #[arg(long = "fault-spec", value_name = "PATH_OR_INLINE")]
    pub fault_spec: Vec<String>,

    /// Surgical breakpoints: for JVM, a `rewind inspect slice --output-bci-set` file, inline JSON (object or array), or `Class#method#desc@bci:ROLE[,...]`; for Python, a comma-separated `file.py:line[@offset][,...]` list.
    #[arg(long, value_name = "PATH_OR_JSON")]
    pub target_bci_set: Option<String>,

    /// Deterministically shuffle unordered SQL query result row ordering across seeds (Python only).
    #[arg(long)]
    pub sql_row_shuffle: bool,

    /// Detect filesystem case-sensitivity mismatches (e.g. macOS/Windows vs Linux) deterministically (Python only).
    #[arg(long)]
    pub detect_fs_case_mismatch: bool,

    /// Check solo obstruction-freedom and multi-thread livelock progress (not implemented yet: rejected by every runtime).
    #[arg(long)]
    pub check_obstruction_freedom: bool,

    /// Opt-in chaos: run each seed in a seeded non-default timezone, recorded in run.json (JVM only; excluded from --all-deterministic).
    #[arg(long)]
    pub tz_chaos: bool,

    /// Opt-in chaos: run each seed in a seeded non-default locale (casing, decimal separators, digits), recorded in run.json (JVM only; excluded from --all-deterministic).
    #[arg(long)]
    pub locale_chaos: bool,

    /// Opt-in chaos: inject deterministic filesystem latency and transient I/O errors (Python only; excluded from --all-deterministic).
    #[arg(long)]
    pub fs_chaos: bool,

    /// Opt-in chaos: perturb DNS resolution ordering and transient failures (Python only; excluded from --all-deterministic).
    #[arg(long)]
    pub dns_chaos: bool,

    /// Opt-in boundary: record outbound/inbound network wire frames into run artifacts (Python only; excluded from --all-deterministic).
    #[arg(long)]
    pub net_record: bool,

    /// Opt-in boundary: replay recorded network wire frames deterministically offline (Python only; excluded from --all-deterministic).
    #[arg(long)]
    pub net_replay: bool,

    /// Opt-in boundary: propagate Rewind agent and deterministic seed into child subprocesses (not implemented yet: rejected by every runtime).
    #[arg(long)]
    pub propagate_children: bool,
}

impl PerturbationArgs {
    fn build_config(&self, fault_specs: Vec<FaultRule>) -> PerturbationConfig {
        let executor_descriptors = self.executor_descriptors.as_ref().map(|path| {
            if path.exists() {
                std::fs::canonicalize(path)
                    .unwrap_or_else(|_| path.clone())
                    .to_string_lossy()
                    .into_owned()
            } else {
                path.to_string_lossy().into_owned()
            }
        });
        PerturbationConfig {
            clock_chaos: self.clock_chaos,
            clock_epoch: self.clock_epoch.map(Into::into),
            listdir_shuffle: self.listdir_shuffle,
            hermetic_fs: self.hermetic_fs,
            fail_on_unhermetic_fs: self.fail_on_unhermetic_fs,
            scrub_env: self.scrub_env,
            gc_chaos: self.gc_chaos,
            test_order_seed: self.test_order_seed,
            check_state_leak: self.check_state_leak,
            detect_subprocess: self.detect_subprocess,
            detect_lock_cycles: self.detect_lock_cycles,
            detect_races: self.detect_races,
            check_resource_leaks: self.check_resource_leaks,
            cancel_chaos: self.cancel_chaos,
            seed_entropy: self.seed_entropy,
            spurious_wakeups: self.spurious_wakeups,
            stale_reads: self.stale_reads,
            timeout_chaos: self.timeout_chaos,
            interrupt_chaos: self.interrupt_chaos,
            collection_shuffle: self.collection_shuffle,
            check_static_mutation: self.check_static_mutation,
            detect_port_leaks: self.detect_port_leaks,
            detect_check_then_act: self.detect_check_then_act,
            detect_fragile_asserts: self.detect_fragile_asserts,
            shuffle_classpath: self.shuffle_classpath,
            step_cost_ns: self.step_cost_ns,
            sleep_jitter_pct: self.sleep_jitter_pct,
            fail_on_unmanaged: self.fail_on_unmanaged,
            unmanaged_policy: self.unmanaged.map(Into::into),
            executor_descriptors,
            queue_delay_max_ms: self.queue_delay_max_ms,
            fault_specs,
            sql_row_shuffle: self.sql_row_shuffle,
            detect_fs_case_mismatch: self.detect_fs_case_mismatch,
            check_obstruction_freedom: self.check_obstruction_freedom,
            tz_chaos: self.tz_chaos,
            locale_chaos: self.locale_chaos,
            fs_chaos: self.fs_chaos,
            dns_chaos: self.dns_chaos,
            net_record: self.net_record,
            net_replay: self.net_replay,
            propagate_children: self.propagate_children,
            ..PerturbationConfig::default()
        }
    }

    /// Convert parsed CLI flags into a serializable `PerturbationConfig`, validating `--fault-spec`.
    pub fn try_to_config(&self) -> Result<PerturbationConfig> {
        let fault_specs = parse_fault_spec_args(&self.fault_spec)?;
        Ok(self.build_config(fault_specs))
    }

    /// Convert parsed CLI flags into a serializable `PerturbationConfig`.
    pub fn to_config(&self) -> PerturbationConfig {
        self.try_to_config().unwrap_or_else(|err| {
            eprintln!("warning: invalid perturbation configuration: {err:#}");
            self.build_config(Vec::new())
        })
    }
}

/// Shared opt-in perturbation flags excluding `--test-order-seed` (for commands such as
/// `bisect-order` that declare their own `--test-order-seed` flag).
#[derive(Clone, Debug, Default, Args)]
pub struct CommonPerturbationArgs {
    /// Inject deterministic virtual-clock chaos jumps.
    #[arg(long)]
    pub clock_chaos: bool,

    /// Start virtual clock near an edge-case epoch (`midnight`, `leap_day`, `y2038`, `dst`).
    /// On the JVM each run also forces one wall-clock crossing of that edge (monotonic time is
    /// unaffected); seeds vary which wall-clock read crosses (with k = seed % 5, read k+1 is the
    /// first one past the edge), and seeds with seed % 5 == 0 do not cross.
    #[arg(long, value_enum, value_name = "EPOCH")]
    pub clock_epoch: Option<CliClockEpoch>,

    /// Deterministically shuffle directory listing order (`os.listdir`, `File.list`, etc.).
    #[arg(long)]
    pub listdir_shuffle: bool,

    /// Enable hermetic filesystem tracking/isolation.
    #[arg(long)]
    pub hermetic_fs: bool,

    /// Fail runs that perform unhermetic filesystem writes outside isolated roots.
    #[arg(long)]
    pub fail_on_unhermetic_fs: bool,

    /// Clear parent environment variables and seed `USER`, `TZ`, `LANG`.
    #[arg(long)]
    pub scrub_env: bool,

    /// Trigger deterministic GC/finalization pressure at scheduling points.
    #[arg(long)]
    pub gc_chaos: bool,

    /// Check for cross-test mutable state leaks across repeated runs.
    #[arg(long)]
    pub check_state_leak: bool,

    /// Detect child subprocess spawning during test execution.
    #[arg(long)]
    pub detect_subprocess: bool,

    /// Detect potential lock-order inversion cycles across threads.
    #[arg(long)]
    pub detect_lock_cycles: bool,

    /// Detect unsynchronized conflicting memory accesses across threads.
    #[arg(long)]
    pub detect_races: bool,

    /// Check for unclosed/leaked resources at test end.
    #[arg(long)]
    pub check_resource_leaks: bool,

    /// Inject deterministic task/thread cancellation chaos (Python only).
    #[arg(long)]
    pub cancel_chaos: bool,

    /// Perturb RNG / entropy sources deterministically across seeds.
    #[arg(long)]
    pub seed_entropy: bool,

    /// Inject deterministic spurious wakeups on condition variables and wait/notify primitives.
    #[arg(long)]
    pub spurious_wakeups: bool,

    /// Perturb unsynchronized or volatile memory reads to expose stale-read visibility bugs.
    #[arg(long)]
    pub stale_reads: bool,

    /// Inject deterministic virtual-timeout expirations on timed waits, joins, and locks.
    #[arg(long)]
    pub timeout_chaos: bool,

    /// Inject deterministic thread interruptions at interruptible blocking points.
    #[arg(long)]
    pub interrupt_chaos: bool,

    /// Deterministically shuffle unordered collection iteration order across seeds.
    #[arg(long)]
    pub collection_shuffle: bool,

    /// Check for static/global mutable field mutations across test runs.
    #[arg(long)]
    pub check_static_mutation: bool,

    /// Detect leaked/unclosed network ports and sockets at test end.
    #[arg(long)]
    pub detect_port_leaks: bool,

    /// Detect check-then-act TOCTOU patterns on concurrent collections and state.
    #[arg(long)]
    pub detect_check_then_act: bool,

    /// Detect fragile assertions sensitive to ordering, timing, or formatting.
    #[arg(long)]
    pub detect_fragile_asserts: bool,

    /// Deterministically shuffle classpath/module discovery order across seeds.
    #[arg(long)]
    pub shuffle_classpath: bool,

    /// Advance virtual clock by this many nanoseconds per scheduling step.
    #[arg(long, value_name = "NS")]
    pub step_cost_ns: Option<u64>,

    /// Apply deterministic +/- percentage jitter to sleep durations.
    #[arg(long, value_name = "PCT")]
    pub sleep_jitter_pct: Option<u32>,

    /// Fail runs that encounter unmanaged blocking operations.
    #[arg(long)]
    pub fail_on_unmanaged: bool,

    /// Policy for handling unmanaged threads (`adopt`, `ignore`, `fail`).
    #[arg(long, value_enum, value_name = "POLICY")]
    pub unmanaged: Option<CliUnmanagedPolicy>,

    /// Path to JSON executor descriptor definitions for virtualizing thread pools.
    #[arg(long, value_name = "PATH")]
    pub executor_descriptors: Option<PathBuf>,

    /// Maximum artificial queue dispatch delay in milliseconds for executor/queue tasks.
    #[arg(long, alias = "queue-delay", value_name = "MS")]
    pub queue_delay_max_ms: Option<u64>,

    /// Deterministic fault-injection specification (JSON file path, inline JSON, or inline rule).
    #[arg(long = "fault-spec", value_name = "PATH_OR_INLINE")]
    pub fault_spec: Vec<String>,

    /// Surgical breakpoints: for JVM, a `rewind inspect slice --output-bci-set` file, inline JSON (object or array), or `Class#method#desc@bci:ROLE[,...]`; for Python, a comma-separated `file.py:line[@offset][,...]` list.
    #[arg(long, value_name = "PATH_OR_JSON")]
    pub target_bci_set: Option<String>,

    /// Deterministically shuffle unordered SQL query result row ordering across seeds (Python only).
    #[arg(long)]
    pub sql_row_shuffle: bool,

    /// Detect filesystem case-sensitivity mismatches (e.g. macOS/Windows vs Linux) deterministically (Python only).
    #[arg(long)]
    pub detect_fs_case_mismatch: bool,

    /// Check solo obstruction-freedom and multi-thread livelock progress (not implemented yet: rejected by every runtime).
    #[arg(long)]
    pub check_obstruction_freedom: bool,

    /// Opt-in chaos: run each seed in a seeded non-default timezone, recorded in run.json (JVM only; excluded from --all-deterministic).
    #[arg(long)]
    pub tz_chaos: bool,

    /// Opt-in chaos: run each seed in a seeded non-default locale (casing, decimal separators, digits), recorded in run.json (JVM only; excluded from --all-deterministic).
    #[arg(long)]
    pub locale_chaos: bool,

    /// Opt-in chaos: inject deterministic filesystem latency and transient I/O errors (Python only; excluded from --all-deterministic).
    #[arg(long)]
    pub fs_chaos: bool,

    /// Opt-in chaos: perturb DNS resolution ordering and transient failures (Python only; excluded from --all-deterministic).
    #[arg(long)]
    pub dns_chaos: bool,

    /// Opt-in boundary: record outbound/inbound network wire frames into run artifacts (Python only; excluded from --all-deterministic).
    #[arg(long)]
    pub net_record: bool,

    /// Opt-in boundary: replay recorded network wire frames deterministically offline (Python only; excluded from --all-deterministic).
    #[arg(long)]
    pub net_replay: bool,

    /// Opt-in boundary: propagate Rewind agent and deterministic seed into child subprocesses (not implemented yet: rejected by every runtime).
    #[arg(long)]
    pub propagate_children: bool,
}

impl CommonPerturbationArgs {
    /// Convert into `PerturbationArgs` with an explicit `test_order_seed`.
    pub fn to_perturbation_args(&self, test_order_seed: Option<u64>) -> PerturbationArgs {
        PerturbationArgs {
            clock_chaos: self.clock_chaos,
            clock_epoch: self.clock_epoch,
            listdir_shuffle: self.listdir_shuffle,
            hermetic_fs: self.hermetic_fs,
            fail_on_unhermetic_fs: self.fail_on_unhermetic_fs,
            scrub_env: self.scrub_env,
            gc_chaos: self.gc_chaos,
            test_order_seed,
            check_state_leak: self.check_state_leak,
            detect_subprocess: self.detect_subprocess,
            detect_lock_cycles: self.detect_lock_cycles,
            detect_races: self.detect_races,
            check_resource_leaks: self.check_resource_leaks,
            cancel_chaos: self.cancel_chaos,
            seed_entropy: self.seed_entropy,
            spurious_wakeups: self.spurious_wakeups,
            stale_reads: self.stale_reads,
            timeout_chaos: self.timeout_chaos,
            interrupt_chaos: self.interrupt_chaos,
            collection_shuffle: self.collection_shuffle,
            check_static_mutation: self.check_static_mutation,
            detect_port_leaks: self.detect_port_leaks,
            detect_check_then_act: self.detect_check_then_act,
            detect_fragile_asserts: self.detect_fragile_asserts,
            shuffle_classpath: self.shuffle_classpath,
            step_cost_ns: self.step_cost_ns,
            sleep_jitter_pct: self.sleep_jitter_pct,
            fail_on_unmanaged: self.fail_on_unmanaged,
            unmanaged: self.unmanaged,
            executor_descriptors: self.executor_descriptors.clone(),
            queue_delay_max_ms: self.queue_delay_max_ms,
            fault_spec: self.fault_spec.clone(),
            target_bci_set: self.target_bci_set.clone(),
            sql_row_shuffle: self.sql_row_shuffle,
            detect_fs_case_mismatch: self.detect_fs_case_mismatch,
            check_obstruction_freedom: self.check_obstruction_freedom,
            tz_chaos: self.tz_chaos,
            locale_chaos: self.locale_chaos,
            fs_chaos: self.fs_chaos,
            dns_chaos: self.dns_chaos,
            net_record: self.net_record,
            net_replay: self.net_replay,
            propagate_children: self.propagate_children,
        }
    }

    /// Convert parsed CLI flags into a serializable `PerturbationConfig`, validating `--fault-spec`.
    pub fn try_to_config(&self) -> Result<PerturbationConfig> {
        self.to_perturbation_args(None).try_to_config()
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
    /// Sweep fork steps across `[from, to]` to surface suffix failures.
    ForkSweep(ForkSweepArgs),
    /// Inspect canonical events recorded for a run.
    Events(EventsArgs),
    /// List recorded runs in the store.
    Ls(LsArgs),
    /// Statically audit JVM bytecode (`.class`/JARs) for concurrency hazards and Gradle build risks.
    AuditBytecode(AuditBytecodeArgs),
    /// Slice a JVM crash stack trace against compiled bytecode to produce surgical breakpoints.
    SliceCrash(SliceCrashArgs),
}

#[derive(Clone, Debug, Args)]
pub struct CheckArgs {
    /// Number of schedule seeds to execute (must be >= 1); for `--strategy exhaustive` the run budget (256 when omitted).
    #[arg(long, default_value_t = 50, value_name = "N", value_parser = clap::value_parser!(u64).range(1..))]
    pub seeds: u64,

    /// Base deterministic scheduler seed.
    #[arg(long, default_value_t = 0, env = "REWIND_SEED", value_name = "U64")]
    pub seed: u64,

    /// Scheduling strategy (`pct`, `random`, `wakeup`, `pct-sync`, `conflict`, `surgical` (needs `--target-bci-set`), `starve`, `exhaustive`, `guided`, `all`).
    #[arg(long, value_enum, default_value_t = CliStrategy::Pct, env = "REWIND_STRATEGY")]
    pub strategy: CliStrategy,

    /// PCT preemption depth bound.
    #[arg(long, default_value_t = 3, env = "REWIND_DEPTH", value_name = "U32")]
    pub depth: u32,

    /// Maximum context-switch preemptions for `--strategy exhaustive`.
    #[arg(long, default_value_t = 2, value_name = "K")]
    pub max_preemptions: u32,

    /// Maximum scheduler steps per run.
    #[arg(long, default_value_t = 100_000, value_name = "U64")]
    pub max_steps: u64,

    /// Virtual-clock timeout per run (e.g. `30s`, `500ms`).
    #[arg(long, default_value = "30s", value_name = "DUR")]
    pub timeout_virtual: String,

    /// Wall-clock watchdog timeout per worker run (ms or duration like `10s`, `2m`).
    #[arg(long, env = "REWIND_WALL_TIMEOUT_MS", value_name = "MS_OR_DUR")]
    pub wall_timeout: Option<String>,

    /// Preemption granularity (`full` memory/sync or `sync`-only).
    #[arg(long, value_enum, default_value_t = CliGranularity::Full, env = "REWIND_GRANULARITY")]
    pub granularity: CliGranularity,

    /// Number of passing runs to retain in the store.
    #[arg(long, default_value_t = 1, value_name = "K")]
    pub keep_passing: usize,

    /// Parallel worker job count (defaults to available CPUs).
    #[arg(long, value_name = "N")]
    pub jobs: Option<usize>,

    /// Write human-readable `schedule.txt` debug artifacts.
    #[arg(long)]
    pub debug: bool,

    /// Override Rewind run store directory.
    #[arg(long, value_name = "PATH")]
    pub store: Option<PathBuf>,

    /// Emit machine-readable JSON including `"next"` pointers.
    #[arg(long)]
    pub json: bool,

    /// Write JUnit XML summary report to this path.
    #[arg(long, value_name = "PATH")]
    pub junit_xml: Option<PathBuf>,

    /// Skip post-run root-cause analysis and failure clustering.
    #[arg(long)]
    pub no_analyze: bool,

    /// Bypass the deterministic pass-result cache (equivalent to `REWIND_NO_CACHE=1`).
    #[arg(long)]
    pub no_cache: bool,

    /// Re-run previously failing `(seed, strategy)` pairs for the same target before fresh seeds (`--replay-failures-first=false` to disable).
    #[arg(long, num_args = 0..=1, default_missing_value = "true", value_name = "BOOL")]
    pub replay_failures_first: Option<bool>,

    /// Record unmanaged external I/O events without failing.
    #[arg(long)]
    pub detect_external_io: bool,

    /// Fail runs that perform unmanaged external I/O.
    #[arg(long)]
    pub fail_on_external_io: bool,

    /// Legacy comma-separated fault injection modes (prefer `--fault-spec`).
    #[arg(long, value_delimiter = ',', value_name = "MODES")]
    pub fault_inject: Vec<String>,

    /// Enable the deterministic strategy portfolio (`pct`, `wakeup`, `pct-sync`, `conflict`, `starve`) and all zero-false-positive spec-legal detectors the selected runtime implements.
    #[arg(long, alias = "deterministic-all")]
    pub all_deterministic: bool,

    /// Isolate per-run/per-worker ephemeral port ranges to avoid bind collisions across parallel workers.
    #[arg(long)]
    pub port_isolation: bool,

    /// Base TCP port for `--port-isolation` (defaults to 20000).
    #[arg(long, value_name = "PORT")]
    pub port_range_base: Option<u16>,

    /// Number of ports allocated per `--port-isolation` worker block (defaults to 64).
    #[arg(long, value_name = "N")]
    pub port_range_size: Option<u16>,

    /// Run each worker inside an isolated Linux network namespace (`unshare -rn`).
    #[arg(long)]
    pub netns: bool,

    /// Disable persistent warm-worker process pooling (`REWIND_NO_WARM_POOL=1`).
    #[arg(long)]
    pub no_warm_pool: bool,

    #[command(flatten, next_help_heading = "Perturbations & Detectors")]
    pub perturbations: PerturbationArgs,

    /// Target test(s) or script to execute (passed after `--`).
    #[arg(trailing_var_arg = true, value_name = "TARGET", help_heading = "Arguments")]
    pub target: Vec<String>,
}

impl CheckArgs {
    /// `--strategy exhaustive` run budget used when `--seeds` was not given on the command line.
    pub const EXHAUSTIVE_DEFAULT_MAX_RUNS: u64 = 256;

    /// Apply defaults that depend on whether `--seeds` was typed: an omitted `--seeds` gives
    /// `--strategy exhaustive` a 256-run budget, while an explicit `--seeds N` (including 50) is kept.
    pub fn apply_seeds_source(&mut self, seeds_from_command_line: bool) {
        if !seeds_from_command_line && self.strategy == CliStrategy::Exhaustive {
            self.seeds = Self::EXHAUSTIVE_DEFAULT_MAX_RUNS;
        }
    }

    /// Return `true` when deterministic strategy portfolio execution should be used.
    pub fn uses_deterministic_portfolio(&self) -> bool {
        self.strategy == CliStrategy::All
            || (self.all_deterministic && self.strategy == CliStrategy::Pct)
    }

    fn apply_all_deterministic_defaults(&self, cfg: &mut PerturbationConfig) {
        if self.all_deterministic {
            cfg.seed_entropy = true;
            cfg.spurious_wakeups = true;
            cfg.stale_reads = true;
            cfg.listdir_shuffle = true;
            cfg.detect_lock_cycles = true;
            cfg.detect_races = true;
            cfg.check_state_leak = true;
            cfg.collection_shuffle = true;
            cfg.check_static_mutation = true;
            cfg.detect_port_leaks = true;
            cfg.detect_check_then_act = true;
            cfg.sql_row_shuffle = true;
            cfg.detect_fs_case_mismatch = true;
            cfg.check_obstruction_freedom = true;
        }
    }

    /// Resolve effective `PerturbationConfig`, validating `--fault-spec` and applying
    /// `--all-deterministic` zero-false-positive defaults on top of any explicit perturbation flags.
    pub fn try_resolved_perturbations(&self) -> Result<PerturbationConfig> {
        let mut cfg = self.perturbations.try_to_config()?;
        self.apply_all_deterministic_defaults(&mut cfg);
        Ok(cfg)
    }

    /// Resolve effective `PerturbationConfig`, applying `--all-deterministic`
    /// zero-false-positive defaults on top of any explicit perturbation flags.
    pub fn resolved_perturbations(&self) -> PerturbationConfig {
        let mut cfg = self.perturbations.to_config();
        self.apply_all_deterministic_defaults(&mut cfg);
        cfg
    }

    /// Clone `self` with `--all-deterministic` zero-false-positive perturbation
    /// flags materialized into `self.perturbations`.
    pub fn with_resolved_perturbations(&self) -> Self {
        let mut cloned = self.clone();
        if self.all_deterministic {
            cloned.perturbations.seed_entropy = true;
            cloned.perturbations.spurious_wakeups = true;
            cloned.perturbations.stale_reads = true;
            cloned.perturbations.listdir_shuffle = true;
            cloned.perturbations.detect_lock_cycles = true;
            cloned.perturbations.detect_races = true;
            cloned.perturbations.check_state_leak = true;
            cloned.perturbations.collection_shuffle = true;
            cloned.perturbations.check_static_mutation = true;
            cloned.perturbations.detect_port_leaks = true;
            cloned.perturbations.detect_check_then_act = true;
            cloned.perturbations.sql_row_shuffle = true;
            cloned.perturbations.detect_fs_case_mismatch = true;
            cloned.perturbations.check_obstruction_freedom = true;
        }
        cloned
    }
}

/// Use a zone with a daylight saving transition for the DST clock fixture.
pub fn effective_timezone_for_clock_epoch(timezone: &str, clock_epoch: Option<ClockEpoch>) -> String {
    use rewind_core::prng::perturbation_caps::DST_TIMEZONE;
    use rewind_core::schema::DEFAULT_TIMEZONE;
    match (timezone, clock_epoch) {
        ("" | DEFAULT_TIMEZONE, Some(ClockEpoch::Dst)) => DST_TIMEZONE,
        ("", _) => DEFAULT_TIMEZONE,
        (zone, _) => zone,
    }
    .to_string()
}

#[derive(Clone, Debug, Args)]
pub struct ReplayArgs {
    /// Run ID or unique prefix (>= 4 chars).
    pub run_id: String,

    /// Override Rewind run store directory.
    #[arg(long, value_name = "PATH")]
    pub store: Option<PathBuf>,

    /// Write human-readable `schedule.txt` debug artifacts.
    #[arg(long)]
    pub debug: bool,

    /// Override maximum scheduler steps (defaults to parent run).
    #[arg(long, value_name = "U64")]
    pub max_steps: Option<u64>,

    /// Override virtual-clock timeout (e.g. `30s`, `500ms`).
    #[arg(long, value_name = "DUR")]
    pub timeout_virtual: Option<String>,

    /// Wall-clock watchdog timeout per worker run (ms or duration like `10s`, `2m`).
    #[arg(long, env = "REWIND_WALL_TIMEOUT_MS", value_name = "MS_OR_DUR")]
    pub wall_timeout: Option<String>,

    /// Override preemption granularity (`full` or `sync`).
    #[arg(long, value_enum)]
    pub granularity: Option<CliGranularity>,

    /// Emit machine-readable JSON including `"next"` pointers.
    #[arg(long)]
    pub json: bool,
}

#[derive(Clone, Debug, Args)]
pub struct ForkArgs {
    /// Parent run ID or unique prefix (>= 4 chars).
    pub run_id: String,

    /// Optional positional step (`fork <RUN_ID> <STEP> --seed <X>`).
    #[arg(value_name = "STEP")]
    pub step_pos: Option<u64>,

    /// Step to fork from (`fork <RUN_ID> --from <STEP> --seed <X>`).
    #[arg(long = "from", value_name = "STEP")]
    pub from_flag: Option<u64>,

    /// Scheduling seed from `<STEP> + 1`.
    #[arg(long, value_name = "U64")]
    pub seed: Option<u64>,

    /// Scheduling strategy from `<STEP> + 1` (`pct`, `pct-sync`, `wakeup`, `conflict`, `surgical` (needs `REWIND_TARGET_BCI_SET`), `starve`, `random`).
    #[arg(long, value_enum)]
    pub strategy: Option<CliStrategy>,

    /// Override PCT preemption depth bound (defaults to parent run).
    #[arg(long, value_name = "U32")]
    pub depth: Option<u32>,

    /// Override maximum scheduler steps (defaults to parent run).
    #[arg(long, value_name = "U64")]
    pub max_steps: Option<u64>,

    /// Override virtual-clock timeout (defaults to parent run).
    #[arg(long, value_name = "DUR")]
    pub timeout_virtual: Option<String>,

    /// Wall-clock watchdog timeout per worker run (ms or duration like `10s`, `2m`).
    #[arg(long, env = "REWIND_WALL_TIMEOUT_MS", value_name = "MS_OR_DUR")]
    pub wall_timeout: Option<String>,

    /// Override preemption granularity (`full` or `sync`).
    #[arg(long, value_enum)]
    pub granularity: Option<CliGranularity>,

    /// Write human-readable `schedule.txt` debug artifacts.
    #[arg(long)]
    pub debug: bool,

    #[command(flatten, next_help_heading = "Snapshot Options")]
    pub snapshot: SnapshotCliArgs,

    /// Override Rewind run store directory.
    #[arg(long, value_name = "PATH", help_heading = "Output & Store Options")]
    pub store: Option<PathBuf>,

    /// Emit machine-readable JSON including `"next"` pointers.
    #[arg(long, help_heading = "Output & Store Options")]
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
pub struct ForkSweepArgs {
    /// Parent run ID or unique prefix (>= 4 chars).
    pub run_id: String,

    /// Start of fork-step window (inclusive).
    #[arg(long = "from", value_name = "STEP")]
    pub from: u64,

    /// End of fork-step window (inclusive, clamped to parent run steps).
    #[arg(long = "to", value_name = "STEP")]
    pub to: u64,

    /// Step stride across `[from, to]` (must be >= 1).
    #[arg(long, default_value_t = 1, value_name = "K")]
    pub stride: u64,

    /// Number of seeds to run at each fork step (must be >= 1).
    #[arg(long, default_value_t = 1, value_name = "N", value_parser = clap::value_parser!(u64).range(1..))]
    pub seeds: u64,

    /// Starting seed for each fork step.
    #[arg(long, default_value_t = 0, value_name = "S")]
    pub seed: u64,

    /// Scheduling strategy (`wakeup`, `pct`, `pct-sync`, `conflict`, `surgical` (needs `REWIND_TARGET_BCI_SET`), `starve`, or `random`).
    #[arg(long, value_enum, default_value_t = CliStrategy::Wakeup)]
    pub strategy: CliStrategy,

    /// Continue sweeping remaining steps/seeds even after a failure is found.
    #[arg(long)]
    pub keep_going: bool,

    /// Parallel worker job count.
    #[arg(long, value_name = "N")]
    pub jobs: Option<usize>,

    /// Override PCT preemption depth bound (defaults to parent run's depth).
    #[arg(long, value_name = "U32")]
    pub depth: Option<u32>,

    /// Override maximum steps (defaults to parent run's maxSteps).
    #[arg(long, value_name = "U64")]
    pub max_steps: Option<u64>,

    /// Override virtual timeout (defaults to parent run's timeoutVirtualNs).
    #[arg(long, value_name = "DUR")]
    pub timeout_virtual: Option<String>,

    /// Wall-clock watchdog timeout per worker run (ms or duration like `10s`, `2m`).
    #[arg(long, env = "REWIND_WALL_TIMEOUT_MS", value_name = "MS_OR_DUR")]
    pub wall_timeout: Option<String>,

    /// Override instrumentation granularity (`full` or `sync`).
    #[arg(long, value_enum)]
    pub granularity: Option<CliGranularity>,

    /// Retain passing ephemeral fork runs in the store.
    #[arg(long)]
    pub keep_passing: bool,

    /// Write debug schedule.txt artifacts.
    #[arg(long)]
    pub debug: bool,

    /// Disable persistent warm-worker process pooling (`REWIND_NO_WARM_POOL=1`).
    #[arg(long)]
    pub no_warm_pool: bool,

    /// Keypoint snapshot acceleration options.
    #[command(flatten, next_help_heading = "Snapshot Options")]
    pub snapshot: SnapshotCliArgs,

    /// Override run store directory.
    #[arg(long, value_name = "PATH", help_heading = "Output & Store Options")]
    pub store: Option<PathBuf>,

    /// Emit machine-readable JSON output.
    #[arg(long, help_heading = "Output & Store Options")]
    pub json: bool,
}

#[derive(Clone, Debug, Args)]
pub struct EventsArgs {
    /// Run ID or unique prefix (>= 4 chars).
    pub run_id: String,

    /// First step to include (inclusive).
    #[arg(long, value_name = "STEP")]
    pub from: Option<u64>,

    /// Last step to include (inclusive).
    #[arg(long, value_name = "STEP")]
    pub to: Option<u64>,

    /// Filter events by thread ID (e.g. `T0` or `T1`).
    #[arg(long, visible_alias = "tid", value_name = "TID")]
    pub thread: Option<String>,

    /// Filter events by canonical kind (e.g. `MEM_READ`, `MEM_WRITE`, `SYNC_BLOCK`, `LOCK_ACQUIRE`, `SLEEP`).
    #[arg(long, value_name = "KIND")]
    pub kind: Option<String>,

    /// Maximum number of events to output.
    #[arg(long, value_name = "N")]
    pub limit: Option<usize>,

    /// Emit machine-readable JSON including `"next"` pointers.
    #[arg(long)]
    pub json: bool,

    /// Override Rewind run store directory.
    #[arg(long, value_name = "PATH")]
    pub store: Option<PathBuf>,
}

#[derive(Clone, Debug, Args)]
pub struct LsArgs {
    /// Filter runs by status (`pass`, `fail`, `deadlock`, `timeout`, `unmanaged_error`, `divergence`, `harness_error`).
    #[arg(long, value_name = "STATUS")]
    pub status: Option<String>,

    /// Filter runs whose target contains this substring.
    #[arg(long, value_name = "SUBSTR")]
    pub target: Option<String>,

    /// Maximum number of runs to list.
    #[arg(long, default_value_t = 50, value_name = "N")]
    pub limit: usize,

    /// Emit machine-readable JSON.
    #[arg(long)]
    pub json: bool,

    /// Override Rewind run store directory.
    #[arg(long, value_name = "PATH")]
    pub store: Option<PathBuf>,
}

/// Statically audit JVM bytecode (`.class` files and JARs) for concurrency bugs and Gradle hazards.
#[derive(Clone, Debug, Default, Args)]
pub struct AuditBytecodeArgs {
    /// Classpath roots (`.class` files, directories, or `.jar`/`.zip` archives) to scan.
    #[arg(long = "classpath", short = 'c', value_name = "PATH")]
    pub classpath: Vec<PathBuf>,

    /// Gradle project directory for automatic bytecode root discovery (`build/classes`, `buildSrc`, `build-logic`).
    #[arg(long, value_name = "DIR")]
    pub project_dir: Option<PathBuf>,

    /// Enable Gradle static bytecode checks (nondeterministic APIs, unhermetic I/O, shared mutable state).
    #[arg(long)]
    pub gradle: bool,

    /// Write precomputed class summary binary (e.g. `.rewind/class-summary-v1.bin`) to this path.
    #[arg(long, value_name = "PATH")]
    pub write_summary: Option<PathBuf>,

    /// Target Java release version when scanning multi-release JARs (`META-INF/versions/<N>`).
    #[arg(long, value_name = "RELEASE")]
    pub java_release: Option<u16>,

    /// Emit machine-readable JSON output.
    #[arg(long)]
    pub json: bool,
}

/// Slice a JVM crash stack trace against compiled bytecode to produce surgical breakpoints.
#[derive(Clone, Debug, Default, Args)]
pub struct SliceCrashArgs {
    /// Classpath roots (`.class` files, directories, or `.jar`/`.zip` archives) to resolve frames against.
    #[arg(long = "classpath", short = 'c', value_name = "PATH")]
    pub classpath: Vec<PathBuf>,

    /// Path to a file containing the JVM crash stack trace.
    #[arg(long, value_name = "PATH")]
    pub stack_trace_file: Option<PathBuf>,

    /// Inline JVM crash stack trace text.
    #[arg(long, value_name = "TEXT")]
    pub stack_trace: Option<String>,

    /// Write the generated `TargetBciSet` JSON to this path for `rewind check --strategy surgical --target-bci-set`.
    #[arg(long, value_name = "PATH")]
    pub output_bci_set: Option<PathBuf>,

    /// Emit machine-readable JSON output.
    #[arg(long)]
    pub json: bool,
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

/// Parse a wall-clock timeout string (`"5000"` or `"10s"`) into positive milliseconds.
pub fn parse_wall_timeout_ms(raw: &str) -> Result<u64> {
    rewind_core::runner::parse_wall_timeout_ms_str(raw).ok_or_else(|| {
        anyhow::anyhow!(
            "invalid wall-clock timeout '{raw}' (expected positive ms or duration with ns/us/ms/s/m/h)"
        )
    })
}

/// Resolve effective wall-clock timeout in milliseconds from CLI flag, `REWIND_WALL_TIMEOUT_MS`,
/// or `DEFAULT_WALL_TIMEOUT_MS`.
pub fn resolve_wall_timeout_ms(flag: Option<&str>) -> Result<u64> {
    if let Some(raw) = flag {
        return parse_wall_timeout_ms(raw);
    }
    if let Ok(raw) = std::env::var("REWIND_WALL_TIMEOUT_MS") {
        if !raw.trim().is_empty() {
            return parse_wall_timeout_ms(&raw);
        }
    }
    Ok(rewind_core::schema::DEFAULT_WALL_TIMEOUT_MS)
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
    fn check_and_fork_sweep_reject_zero_seeds_at_parse_time() {
        let err = RewindCli::<EmptyExtra>::try_parse_from([
            "rewindpy",
            "check",
            "--seeds",
            "0",
            "--",
            "tests/test_counter.py::test_buggy",
        ])
        .unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation);
        assert_eq!(err.exit_code(), 2);
        assert!(err.to_string().contains("--seeds"), "{err}");

        let err = RewindCli::<EmptyExtra>::try_parse_from([
            "rewindpy",
            "fork-sweep",
            "abcd1234",
            "--from",
            "1",
            "--to",
            "2",
            "--seeds",
            "0",
        ])
        .unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation);

        let ok = RewindCli::<EmptyExtra>::try_parse_from([
            "rewindpy",
            "check",
            "--seeds",
            "1",
            "tests/test_counter.py",
        ])
        .unwrap();
        match ok.command {
            CliCommand::Check(c) => assert_eq!(c.seeds, 1),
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

    #[test]
    fn check_parses_all_perturbation_flags_and_epoch_alias() {
        let cli = RewindCli::<EmptyExtra>::try_parse_from([
            "rewindpy",
            "check",
            "--clock-chaos",
            "--clock-epoch",
            "leap-day",
            "--listdir-shuffle",
            "--hermetic-fs",
            "--fail-on-unhermetic-fs",
            "--scrub-env",
            "--gc-chaos",
            "--test-order-seed",
            "12345",
            "--check-state-leak",
            "--detect-subprocess",
            "--detect-lock-cycles",
            "--detect-races",
            "--check-resource-leaks",
            "--cancel-chaos",
            "--seed-entropy",
            "--spurious-wakeups",
            "--stale-reads",
            "--timeout-chaos",
            "--interrupt-chaos",
            "--collection-shuffle",
            "--check-static-mutation",
            "--detect-port-leaks",
            "--detect-check-then-act",
            "--detect-fragile-asserts",
            "--shuffle-classpath",
            "--",
            "tests/test_p.py::test_fn",
        ])
        .unwrap();

        match cli.command {
            CliCommand::Check(c) => {
                let cfg = c.perturbations.to_config();
                assert_eq!(
                    cfg,
                    PerturbationConfig {
                        clock_chaos: true,
                        clock_epoch: Some(ClockEpoch::LeapDay),
                        listdir_shuffle: true,
                        hermetic_fs: true,
                        fail_on_unhermetic_fs: true,
                        scrub_env: true,
                        gc_chaos: true,
                        test_order_seed: Some(12345),
                        check_state_leak: true,
                        detect_subprocess: true,
                        detect_lock_cycles: true,
                        detect_races: true,
                        check_resource_leaks: true,
                        cancel_chaos: true,
                        seed_entropy: true,
                        spurious_wakeups: true,
                        stale_reads: true,
                        timeout_chaos: true,
                        interrupt_chaos: true,
                        collection_shuffle: true,
                        check_static_mutation: true,
                        detect_port_leaks: true,
                        detect_check_then_act: true,
                        detect_fragile_asserts: true,
                        shuffle_classpath: true,
                        step_cost_ns: None,
                        sleep_jitter_pct: None,
                        fail_on_unmanaged: false,
                        unmanaged_policy: None,
                        executor_descriptors: None,
                        queue_delay_max_ms: None,
                        fault_specs: Vec::new(),
                        ..PerturbationConfig::default()
                    }
                );

                let common = CommonPerturbationArgs {
                    clock_chaos: true,
                    clock_epoch: Some(CliClockEpoch::LeapDay),
                    listdir_shuffle: true,
                    hermetic_fs: true,
                    fail_on_unhermetic_fs: true,
                    scrub_env: true,
                    gc_chaos: true,
                    check_state_leak: true,
                    detect_subprocess: true,
                    detect_lock_cycles: true,
                    detect_races: true,
                    check_resource_leaks: true,
                    cancel_chaos: true,
                    seed_entropy: true,
                    spurious_wakeups: true,
                    stale_reads: true,
                    timeout_chaos: true,
                    interrupt_chaos: true,
                    collection_shuffle: true,
                    check_static_mutation: true,
                    detect_port_leaks: true,
                    detect_check_then_act: true,
                    detect_fragile_asserts: true,
                    shuffle_classpath: true,
                    step_cost_ns: None,
                    sleep_jitter_pct: None,
                    fail_on_unmanaged: false,
                    unmanaged: None,
                    executor_descriptors: None,
                    queue_delay_max_ms: None,
                    fault_spec: Vec::new(),
                    target_bci_set: None,
                    ..CommonPerturbationArgs::default()
                };
                assert_eq!(common.to_perturbation_args(Some(12345)).to_config(), cfg);
            }
            _ => panic!("expected check"),
        }

        let cli_snake = RewindCli::<EmptyExtra>::try_parse_from([
            "rewindjvm",
            "check",
            "--clock-epoch",
            "leap_day",
            "--",
            "SampleTest",
        ])
        .unwrap();
        match cli_snake.command {
            CliCommand::Check(c) => {
                assert_eq!(c.perturbations.clock_epoch, Some(CliClockEpoch::LeapDay));
            }
            _ => panic!("expected check"),
        }
    }

    #[test]
    fn check_rejects_unknown_flags_before_separator_and_forwards_args_after_separator() {
        let err = RewindCli::<EmptyExtra>::try_parse_from([
            "rewindjvm",
            "check",
            "--definitely-unknown-flag",
            "SampleTest",
        ]);
        assert!(
            err.is_err(),
            "unknown flag before `--` must be rejected instead of swallowed as target"
        );

        let cli = RewindCli::<EmptyExtra>::try_parse_from([
            "rewindjvm",
            "check",
            "--seeds",
            "50",
            "--",
            "org.testng.TestNG",
            "-testclass",
            "com.example.MyTest",
            "suite.xml",
        ])
        .unwrap();
        match cli.command {
            CliCommand::Check(c) => {
                assert_eq!(c.seeds, 50);
                assert_eq!(
                    c.target,
                    vec![
                        "org.testng.TestNG",
                        "-testclass",
                        "com.example.MyTest",
                        "suite.xml",
                    ]
                );
            }
            _ => panic!("expected check"),
        }
    }

    #[test]
    fn check_and_fork_parse_wakeup_and_pct_sync_strategies() {
        let cli_wakeup = RewindCli::<EmptyExtra>::try_parse_from([
            "rewindjvm",
            "check",
            "--strategy",
            "wakeup",
            "--",
            "SampleTest",
        ])
        .unwrap();
        match cli_wakeup.command {
            CliCommand::Check(c) => {
                assert_eq!(c.strategy, CliStrategy::Wakeup);
                assert_eq!(StrategyKind::from(c.strategy), StrategyKind::Wakeup);
            }
            _ => panic!("expected check"),
        }

        let cli_pct_sync = RewindCli::<EmptyExtra>::try_parse_from([
            "rewindpy",
            "check",
            "--strategy",
            "pct-sync",
            "--",
            "tests/test_a.py::test_fn",
        ])
        .unwrap();
        match cli_pct_sync.command {
            CliCommand::Check(c) => {
                assert_eq!(c.strategy, CliStrategy::PctSync);
                assert_eq!(StrategyKind::from(c.strategy), StrategyKind::PctSync);
            }
            _ => panic!("expected check"),
        }

        let cli_pct_sync_alias = RewindCli::<EmptyExtra>::try_parse_from([
            "rewindpy",
            "fork",
            "abcd1234",
            "10",
            "--strategy",
            "pct_sync",
        ])
        .unwrap();
        match cli_pct_sync_alias.command {
            CliCommand::Fork(f) => assert_eq!(f.strategy, Some(CliStrategy::PctSync)),
            _ => panic!("expected fork"),
        }

        let cli_sweep = RewindCli::<EmptyExtra>::try_parse_from([
            "rewindjvm",
            "fork-sweep",
            "abcd1234",
            "--from",
            "5",
            "--to",
            "25",
            "--stride",
            "2",
            "--seeds",
            "3",
            "--seed",
            "10",
            "--strategy",
            "pct-sync",
            "--keep-going",
            "--jobs",
            "4",
            "--json",
        ])
        .unwrap();
        match cli_sweep.command {
            CliCommand::ForkSweep(fs) => {
                assert_eq!(fs.run_id, "abcd1234");
                assert_eq!(fs.from, 5);
                assert_eq!(fs.to, 25);
                assert_eq!(fs.stride, 2);
                assert_eq!(fs.seeds, 3);
                assert_eq!(fs.seed, 10);
                assert_eq!(fs.strategy, CliStrategy::PctSync);
                assert!(fs.keep_going);
                assert_eq!(fs.jobs, Some(4));
                assert!(fs.json);
            }
            _ => panic!("expected fork-sweep"),
        }

        let cli_conflict = RewindCli::<EmptyExtra>::try_parse_from([
            "rewindpy",
            "check",
            "--strategy",
            "conflict",
            "--",
            "tests/test_a.py::test_fn",
        ])
        .unwrap();
        match cli_conflict.command {
            CliCommand::Check(c) => {
                assert_eq!(c.strategy, CliStrategy::Conflict);
                assert_eq!(StrategyKind::from(c.strategy), StrategyKind::Conflict);
            }
            _ => panic!("expected check"),
        }

        let cli_starve_check = RewindCli::<EmptyExtra>::try_parse_from([
            "rewindjvm",
            "check",
            "--strategy",
            "starve",
            "--",
            "SampleTest",
        ])
        .unwrap();
        match cli_starve_check.command {
            CliCommand::Check(c) => {
                assert_eq!(c.strategy, CliStrategy::Starve);
                assert_eq!(StrategyKind::from(c.strategy), StrategyKind::Starve);
            }
            _ => panic!("expected check"),
        }

        let cli_starve_fork = RewindCli::<EmptyExtra>::try_parse_from([
            "rewindjvm",
            "fork",
            "abcd1234",
            "10",
            "--strategy",
            "starve",
        ])
        .unwrap();
        match cli_starve_fork.command {
            CliCommand::Fork(f) => assert_eq!(f.strategy, Some(CliStrategy::Starve)),
            _ => panic!("expected fork"),
        }

        let cli_starve_sweep = RewindCli::<EmptyExtra>::try_parse_from([
            "rewindpy",
            "fork-sweep",
            "abcd1234",
            "--from",
            "1",
            "--to",
            "5",
            "--strategy",
            "starve",
        ])
        .unwrap();
        match cli_starve_sweep.command {
            CliCommand::ForkSweep(fs) => assert_eq!(fs.strategy, CliStrategy::Starve),
            _ => panic!("expected fork-sweep"),
        }
    }

    #[test]
    fn check_parses_strategy_all_and_all_deterministic_flags() {
        let cli_all = RewindCli::<EmptyExtra>::try_parse_from([
            "rewindjvm",
            "check",
            "--strategy",
            "all",
            "--",
            "SampleTest",
        ])
        .unwrap();
        match cli_all.command {
            CliCommand::Check(c) => {
                assert_eq!(c.strategy, CliStrategy::All);
                assert!(!c.all_deterministic);
                assert!(c.uses_deterministic_portfolio());
            }
            _ => panic!("expected check"),
        }

        let cli_det = RewindCli::<EmptyExtra>::try_parse_from([
            "rewindpy",
            "check",
            "--all-deterministic",
            "--",
            "tests/test_a.py::test_fn",
        ])
        .unwrap();
        match cli_det.command {
            CliCommand::Check(c) => {
                assert!(c.all_deterministic);
                assert_eq!(c.strategy, CliStrategy::Pct);
                assert!(c.uses_deterministic_portfolio());
            }
            _ => panic!("expected check"),
        }

        let cli_det_alias = RewindCli::<EmptyExtra>::try_parse_from([
            "rewindpy",
            "check",
            "--deterministic-all",
            "--strategy",
            "starve",
            "--",
            "tests/test_a.py::test_fn",
        ])
        .unwrap();
        match cli_det_alias.command {
            CliCommand::Check(c) => {
                assert!(c.all_deterministic);
                assert_eq!(c.strategy, CliStrategy::Starve);
                assert!(!c.uses_deterministic_portfolio());
            }
            _ => panic!("expected check"),
        }
    }

    #[test]
    fn check_parses_no_cache_exhaustive_and_guided_strategies() {
        let cli_exhaustive = RewindCli::<EmptyExtra>::try_parse_from([
            "rewindjvm",
            "check",
            "--no-cache",
            "--strategy",
            "exhaustive",
            "--",
            "SampleTest",
        ])
        .unwrap();
        match cli_exhaustive.command {
            CliCommand::Check(c) => {
                assert!(c.no_cache);
                assert_eq!(c.strategy, CliStrategy::Exhaustive);
                assert_eq!(StrategyKind::from(c.strategy), StrategyKind::Exhaustive);
                assert!(!c.uses_deterministic_portfolio());
            }
            _ => panic!("expected check"),
        }

        let cli_guided = RewindCli::<EmptyExtra>::try_parse_from([
            "rewindpy",
            "check",
            "--strategy",
            "guided",
            "--",
            "tests/test_a.py::test_fn",
        ])
        .unwrap();
        match cli_guided.command {
            CliCommand::Check(c) => {
                assert!(!c.no_cache);
                assert_eq!(c.strategy, CliStrategy::Guided);
                assert_eq!(c.max_preemptions, 2);
                assert_eq!(StrategyKind::from(c.strategy), StrategyKind::Guided);
                assert!(!c.uses_deterministic_portfolio());
            }
            _ => panic!("expected check"),
        }

        let cli_exhaustive_k = RewindCli::<EmptyExtra>::try_parse_from([
            "rewindjvm",
            "check",
            "--strategy",
            "exhaustive",
            "--max-preemptions",
            "3",
            "--",
            "SampleTest",
        ])
        .unwrap();
        match cli_exhaustive_k.command {
            CliCommand::Check(c) => {
                assert_eq!(c.strategy, CliStrategy::Exhaustive);
                assert_eq!(c.max_preemptions, 3);
                assert_eq!(StrategyKind::from(c.strategy), StrategyKind::Exhaustive);
            }
            _ => panic!("expected check"),
        }
    }

    #[test]
    fn all_deterministic_enables_zero_fp_detectors_and_keeps_opt_in_flags_off() {
        let cli = RewindCli::<EmptyExtra>::try_parse_from([
            "rewindjvm",
            "check",
            "--all-deterministic",
            "--",
            "SampleTest",
        ])
        .unwrap();
        let check = match cli.command {
            CliCommand::Check(c) => c,
            _ => panic!("expected check"),
        };

        let resolved = check.resolved_perturbations();
        let materialized = check.with_resolved_perturbations().perturbations.to_config();
        assert_eq!(resolved, materialized);

        assert!(resolved.seed_entropy);
        assert!(check.try_resolved_perturbations().unwrap().seed_entropy);
        assert!(resolved.spurious_wakeups);
        assert!(resolved.stale_reads);
        assert!(resolved.listdir_shuffle);
        assert!(resolved.detect_lock_cycles);
        assert!(resolved.detect_races);
        assert!(resolved.check_state_leak);
        assert!(resolved.collection_shuffle);
        assert!(resolved.check_static_mutation);
        assert!(resolved.detect_port_leaks);
        assert!(resolved.detect_check_then_act);

        // Opt-in / adversarial flags remain false
        assert!(!resolved.detect_fragile_asserts);
        assert!(!resolved.shuffle_classpath);
        assert!(!resolved.timeout_chaos);
        assert!(!resolved.interrupt_chaos);
    }

    #[test]
    fn check_parses_step_cost_sleep_jitter_fail_on_unmanaged_and_wall_timeout() {
        let cli_ms = RewindCli::<EmptyExtra>::try_parse_from([
            "rewindjvm",
            "check",
            "--step-cost-ns",
            "2500",
            "--sleep-jitter-pct",
            "25",
            "--fail-on-unmanaged",
            "--wall-timeout",
            "5000",
            "--",
            "SampleTest",
        ])
        .unwrap();
        match cli_ms.command {
            CliCommand::Check(c) => {
                let cfg = c.perturbations.to_config();
                assert_eq!(cfg.step_cost_ns, Some(2500));
                assert_eq!(cfg.sleep_jitter_pct, Some(25));
                assert!(cfg.fail_on_unmanaged);
                assert_eq!(c.wall_timeout.as_deref(), Some("5000"));
                assert_eq!(
                    resolve_wall_timeout_ms(c.wall_timeout.as_deref()).unwrap(),
                    5000
                );
            }
            _ => panic!("expected check"),
        }

        let cli_dur = RewindCli::<EmptyExtra>::try_parse_from([
            "rewindpy",
            "check",
            "--wall-timeout",
            "10s",
            "--",
            "tests/test_a.py",
        ])
        .unwrap();
        match cli_dur.command {
            CliCommand::Check(c) => {
                assert_eq!(c.wall_timeout.as_deref(), Some("10s"));
                assert_eq!(
                    resolve_wall_timeout_ms(c.wall_timeout.as_deref()).unwrap(),
                    10_000
                );
            }
            _ => panic!("expected check"),
        }

        let replay_cli = RewindCli::<EmptyExtra>::try_parse_from([
            "rewindjvm",
            "replay",
            "abcd1234",
            "--wall-timeout",
            "2m",
        ])
        .unwrap();
        match replay_cli.command {
            CliCommand::Replay(r) => {
                assert_eq!(resolve_wall_timeout_ms(r.wall_timeout.as_deref()).unwrap(), 120_000);
            }
            _ => panic!("expected replay"),
        }

        let fork_cli = RewindCli::<EmptyExtra>::try_parse_from([
            "rewindjvm",
            "fork",
            "abcd1234",
            "3",
            "--wall-timeout",
            "500ms",
        ])
        .unwrap();
        match fork_cli.command {
            CliCommand::Fork(f) => {
                assert_eq!(resolve_wall_timeout_ms(f.wall_timeout.as_deref()).unwrap(), 500);
            }
            _ => panic!("expected fork"),
        }

        let sweep_cli = RewindCli::<EmptyExtra>::try_parse_from([
            "rewindjvm",
            "fork-sweep",
            "abcd1234",
            "--from",
            "1",
            "--to",
            "5",
            "--wall-timeout",
            "15s",
        ])
        .unwrap();
        match sweep_cli.command {
            CliCommand::ForkSweep(fs) => {
                assert_eq!(resolve_wall_timeout_ms(fs.wall_timeout.as_deref()).unwrap(), 15_000);
            }
            _ => panic!("expected fork-sweep"),
        }

        assert!(parse_wall_timeout_ms("0").is_err());
        assert!(parse_wall_timeout_ms("bogus").is_err());
    }

    #[test]
    fn check_parses_replay_failures_first_flag() {
        let omitted = RewindCli::<EmptyExtra>::try_parse_from([
            "rewindjvm",
            "check",
            "--",
            "SampleTest",
        ])
        .unwrap();
        match omitted.command {
            CliCommand::Check(c) => assert_eq!(c.replay_failures_first, None),
            _ => panic!("expected check"),
        }

        let bare = RewindCli::<EmptyExtra>::try_parse_from([
            "rewindjvm",
            "check",
            "--replay-failures-first",
            "--",
            "SampleTest",
        ])
        .unwrap();
        match bare.command {
            CliCommand::Check(c) => assert_eq!(c.replay_failures_first, Some(true)),
            _ => panic!("expected check"),
        }

        let explicit_false = RewindCli::<EmptyExtra>::try_parse_from([
            "rewindjvm",
            "check",
            "--replay-failures-first=false",
            "--",
            "SampleTest",
        ])
        .unwrap();
        match explicit_false.command {
            CliCommand::Check(c) => assert_eq!(c.replay_failures_first, Some(false)),
            _ => panic!("expected check"),
        }
    }

    #[test]
    fn check_parses_unmanaged_executor_queue_fault_spec_and_network_flags() {
        static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let uniq = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir();
        std::fs::create_dir_all(&root).unwrap();
        let tmp_dir = root.join(format!(
            "rewind_cli_flags_test_{}_{}_{}",
            std::process::id(),
            uniq,
            seq
        ));
        std::fs::create_dir(&tmp_dir).unwrap();
        let exec_file = tmp_dir.join("executors.json");
        std::fs::write(&exec_file, "[]").unwrap();

        let cli = RewindCli::<EmptyExtra>::try_parse_from([
            "rewindjvm",
            "check",
            "--unmanaged",
            "adopt",
            "--executor-descriptors",
            exec_file.to_str().unwrap(),
            "--queue-delay-max-ms",
            "25",
            "--fault-spec",
            "http:api.example.com:/v1/orders:1=stream_reset",
            "--fault-spec",
            "grpc:orders.svc=status_code:UNAVAILABLE",
            "--port-isolation",
            "--port-range-base",
            "22000",
            "--port-range-size",
            "32",
            "--netns",
            "--",
            "SampleTest",
        ])
        .unwrap();

        match cli.command {
            CliCommand::Check(c) => {
                assert_eq!(c.perturbations.unmanaged, Some(CliUnmanagedPolicy::Adopt));
                assert_eq!(c.perturbations.executor_descriptors.as_ref(), Some(&exec_file));
                assert_eq!(c.perturbations.queue_delay_max_ms, Some(25));
                assert_eq!(
                    c.perturbations.fault_spec,
                    vec![
                        "http:api.example.com:/v1/orders:1=stream_reset".to_string(),
                        "grpc:orders.svc=status_code:UNAVAILABLE".to_string(),
                    ]
                );
                assert!(c.port_isolation);
                assert_eq!(c.port_range_base, Some(22_000));
                assert_eq!(c.port_range_size, Some(32));
                assert!(c.netns);

                let cfg = c.try_resolved_perturbations().unwrap();
                assert_eq!(cfg.unmanaged_policy, Some(UnmanagedPolicy::Adopt));
                assert_eq!(
                    cfg.executor_descriptors.as_deref(),
                    Some(
                        std::fs::canonicalize(&exec_file)
                            .unwrap()
                            .to_string_lossy()
                            .as_ref()
                    )
                );
                assert_eq!(cfg.queue_delay_max_ms, Some(25));
                assert_eq!(cfg.fault_specs.len(), 2);

                let common = CommonPerturbationArgs {
                    unmanaged: Some(CliUnmanagedPolicy::Ignore),
                    executor_descriptors: Some(PathBuf::from("nonexistent-exec.json")),
                    queue_delay_max_ms: Some(10),
                    fault_spec: vec!["http:api.example.com=status_code:503".to_string()],
                    ..CommonPerturbationArgs::default()
                };
                let common_cfg = common.try_to_config().unwrap();
                assert_eq!(common_cfg.unmanaged_policy, Some(UnmanagedPolicy::Ignore));
                assert_eq!(
                    common_cfg.executor_descriptors.as_deref(),
                    Some("nonexistent-exec.json")
                );
                assert_eq!(common_cfg.queue_delay_max_ms, Some(10));
                assert_eq!(common_cfg.fault_specs.len(), 1);
                assert_eq!(common.to_perturbation_args(None).to_config(), common_cfg);
            }
            _ => panic!("expected check"),
        }

        // Invalid fault-spec must error loudly in try_to_config / try_resolved_perturbations.
        let bad_cli = RewindCli::<EmptyExtra>::try_parse_from([
            "rewindpy",
            "check",
            "--fault-spec",
            "missing_spec.json",
            "--",
            "tests/test_a.py",
        ])
        .unwrap();
        match bad_cli.command {
            CliCommand::Check(c) => {
                assert!(c.perturbations.try_to_config().is_err());
                assert!(c.try_resolved_perturbations().is_err());
            }
            _ => panic!("expected check"),
        }

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn fork_and_fork_sweep_parse_snapshot_flags_and_preserve_defaults() {
        // Default values when snapshot flags are omitted.
        let default_fork = RewindCli::<EmptyExtra>::try_parse_from([
            "rewindjvm",
            "fork",
            "run1234",
            "10",
        ])
        .unwrap();
        match default_fork.command {
            CliCommand::Fork(f) => {
                assert_eq!(f.snapshot.snapshot_mode, CliSnapshotMode::None);
                assert_eq!(f.snapshot.criu_vm, None);
                assert_eq!(f.snapshot.snapshot_threshold_steps, None);
                assert_eq!(f.snapshot.to_run_config(), SnapshotRunConfig::default());
            }
            _ => panic!("expected fork"),
        }

        let default_sweep = RewindCli::<EmptyExtra>::try_parse_from([
            "rewindpy",
            "fork-sweep",
            "run1234",
            "--from",
            "1",
            "--to",
            "5",
        ])
        .unwrap();
        match default_sweep.command {
            CliCommand::ForkSweep(s) => {
                assert_eq!(s.snapshot.snapshot_mode, CliSnapshotMode::None);
                assert_eq!(s.snapshot.criu_vm, None);
                assert_eq!(s.snapshot.snapshot_threshold_steps, None);
                assert_eq!(s.snapshot.to_run_config(), SnapshotRunConfig::default());
            }
            _ => panic!("expected fork-sweep"),
        }

        // Explicit modes and options on both ForkArgs and ForkSweepArgs.
        for (mode_flag, cli_mode, core_mode) in [
            ("none", CliSnapshotMode::None, SnapshotMode::None),
            ("turbo", CliSnapshotMode::Turbo, SnapshotMode::Turbo),
            ("criu", CliSnapshotMode::Criu, SnapshotMode::Criu),
            ("vm", CliSnapshotMode::Vm, SnapshotMode::Vm),
        ] {
            let fork_cli = RewindCli::<EmptyExtra>::try_parse_from([
                "rewindjvm",
                "fork",
                "run1234",
                "--from",
                "42",
                "--snapshot-mode",
                mode_flag,
                "--criu-vm",
                "rewind-criu-custom",
                "--snapshot-threshold-steps",
                "25",
            ])
            .unwrap();
            match fork_cli.command {
                CliCommand::Fork(f) => {
                    assert_eq!(f.snapshot.snapshot_mode, cli_mode);
                    assert_eq!(f.snapshot.criu_vm.as_deref(), Some("rewind-criu-custom"));
                    assert_eq!(f.snapshot.snapshot_threshold_steps, Some(25));
                    let cfg = f.snapshot.to_run_config();
                    assert_eq!(cfg.mode, core_mode);
                    assert_eq!(cfg.criu_vm.as_deref(), Some("rewind-criu-custom"));
                    assert_eq!(cfg.threshold_steps, Some(25));
                    assert_eq!(cfg.turbo_prefix_until_step, None);
                }
                _ => panic!("expected fork"),
            }

            let sweep_cli = RewindCli::<EmptyExtra>::try_parse_from([
                "rewindpy",
                "fork-sweep",
                "run1234",
                "--from",
                "5",
                "--to",
                "15",
                "--snapshot-mode",
                mode_flag,
                "--criu-vm",
                "lima-vm",
                "--snapshot-threshold-steps",
                "100",
            ])
            .unwrap();
            match sweep_cli.command {
                CliCommand::ForkSweep(s) => {
                    assert_eq!(s.snapshot.snapshot_mode, cli_mode);
                    assert_eq!(s.snapshot.criu_vm.as_deref(), Some("lima-vm"));
                    assert_eq!(s.snapshot.snapshot_threshold_steps, Some(100));
                    let cfg = s.snapshot.to_run_config();
                    assert_eq!(cfg.mode, core_mode);
                    assert_eq!(cfg.criu_vm.as_deref(), Some("lima-vm"));
                    assert_eq!(cfg.threshold_steps, Some(100));
                    assert_eq!(cfg.turbo_prefix_until_step, None);
                }
                _ => panic!("expected fork-sweep"),
            }
        }
    }

    #[test]
    fn dst_uses_a_transition_zone_unless_overridden() {
        for zone in ["", "UTC"] {
            assert_eq!(
                effective_timezone_for_clock_epoch(zone, Some(ClockEpoch::Dst)),
                rewind_core::prng::perturbation_caps::DST_TIMEZONE
            );
            assert_eq!(effective_timezone_for_clock_epoch(zone, None), "UTC");
        }
        assert_eq!(
            effective_timezone_for_clock_epoch("Europe/Berlin", Some(ClockEpoch::Dst)),
            "Europe/Berlin"
        );
    }

    #[test]
    fn parses_audit_bytecode_slice_crash_surgical_and_target_bci_set() {
        let audit_cli = RewindCli::<EmptyExtra>::try_parse_from([
            "rewindjvm",
            "audit-bytecode",
            "--classpath",
            "build/classes/java/main",
            "-c",
            "libs/app.jar",
            "--project-dir",
            ".",
            "--gradle",
            "--write-summary",
            ".rewind/class-summary-v1.bin",
            "--java-release",
            "21",
            "--json",
        ])
        .unwrap();
        match audit_cli.command {
            CliCommand::AuditBytecode(a) => {
                assert_eq!(
                    a.classpath,
                    vec![
                        PathBuf::from("build/classes/java/main"),
                        PathBuf::from("libs/app.jar"),
                    ]
                );
                assert_eq!(a.project_dir, Some(PathBuf::from(".")));
                assert!(a.gradle);
                assert_eq!(
                    a.write_summary,
                    Some(PathBuf::from(".rewind/class-summary-v1.bin"))
                );
                assert_eq!(a.java_release, Some(21));
                assert!(a.json);
            }
            _ => panic!("expected audit-bytecode"),
        }

        let slice_cli = RewindCli::<EmptyExtra>::try_parse_from([
            "rewindjvm",
            "slice-crash",
            "-c",
            "build/classes/java/main",
            "--stack-trace-file",
            "crash.txt",
            "--output-bci-set",
            "target-bci.json",
            "--json",
        ])
        .unwrap();
        match slice_cli.command {
            CliCommand::SliceCrash(s) => {
                assert_eq!(s.classpath, vec![PathBuf::from("build/classes/java/main")]);
                assert_eq!(s.stack_trace_file, Some(PathBuf::from("crash.txt")));
                assert_eq!(s.stack_trace, None);
                assert_eq!(s.output_bci_set, Some(PathBuf::from("target-bci.json")));
                assert!(s.json);
            }
            _ => panic!("expected slice-crash"),
        }

        let slice_inline_cli = RewindCli::<EmptyExtra>::try_parse_from([
            "rewindjvm",
            "slice-crash",
            "--classpath",
            "out/classes",
            "--stack-trace",
            "java.lang.NullPointerException\n\tat com.example.App.run(App.java:10)",
        ])
        .unwrap();
        match slice_inline_cli.command {
            CliCommand::SliceCrash(s) => {
                assert_eq!(s.classpath, vec![PathBuf::from("out/classes")]);
                assert!(s.stack_trace.as_deref().unwrap().contains("App.run"));
                assert!(!s.json);
            }
            _ => panic!("expected slice-crash"),
        }

        let check_cli = RewindCli::<EmptyExtra>::try_parse_from([
            "rewindjvm",
            "check",
            "--strategy",
            "surgical",
            "--target-bci-set",
            "target-bci.json",
            "--",
            "com.example.AppTest",
        ])
        .unwrap();
        match check_cli.command {
            CliCommand::Check(c) => {
                assert_eq!(c.strategy, CliStrategy::Surgical);
                assert_eq!(StrategyKind::from(c.strategy), StrategyKind::Surgical);
                assert_eq!(StrategyKind::Surgical.to_string(), "surgical");
                assert_eq!(
                    serde_json::to_value(StrategyKind::Surgical).unwrap(),
                    "surgical"
                );
                assert!(validate_cli_strategy(
                    c.strategy,
                    c.perturbations.target_bci_set.as_deref()
                )
                .is_ok());
                assert_eq!(
                    c.perturbations.target_bci_set.as_deref(),
                    Some("target-bci.json")
                );
            }
            _ => panic!("expected check"),
        }

        let common = CommonPerturbationArgs {
            target_bci_set: Some("{\"breakpoints\":[]}".to_string()),
            ..CommonPerturbationArgs::default()
        };
        assert_eq!(
            common.to_perturbation_args(None).target_bci_set.as_deref(),
            Some("{\"breakpoints\":[]}")
        );
    }

    #[test]
    fn check_parses_wave3_strategies_zero_fp_detectors_and_opt_in_chaos() {
        // 1. `--strategy pos` and `--strategy trust` still parse on check, fork, and fork-sweep
        //    (so the rejection is tailored), but no worker implements them: they are rejected
        //    instead of silently running `conflict` / bounded-BFS `exhaustive`.
        for (strat_str, expected_cli, expected_err) in [
            ("pos", CliStrategy::Pos, "Partial Order Sampling is not implemented"),
            ("trust", CliStrategy::Trust, "TruSt DPOR is not implemented by any worker"),
        ] {
            let cli_check = RewindCli::<EmptyExtra>::try_parse_from([
                "rewindjvm",
                "check",
                "--strategy",
                strat_str,
                "--",
                "SampleTest",
            ])
            .unwrap();
            match cli_check.command {
                CliCommand::Check(c) => {
                    assert_eq!(c.strategy, expected_cli);
                    let err = validate_cli_strategy(c.strategy, None).unwrap_err().to_string();
                    assert!(err.contains(expected_err), "{err}");
                }
                _ => panic!("expected check"),
            }

            let cli_fork = RewindCli::<EmptyExtra>::try_parse_from([
                "rewindjvm",
                "fork",
                "abcd1234",
                "10",
                "--strategy",
                strat_str,
            ])
            .unwrap();
            match cli_fork.command {
                CliCommand::Fork(f) => {
                    assert_eq!(f.strategy, Some(expected_cli));
                    assert!(reject_unimplemented_strategy(expected_cli).is_err());
                }
                _ => panic!("expected fork"),
            }

            let cli_sweep = RewindCli::<EmptyExtra>::try_parse_from([
                "rewindpy",
                "fork-sweep",
                "abcd1234",
                "--from",
                "1",
                "--to",
                "5",
                "--strategy",
                strat_str,
            ])
            .unwrap();
            match cli_sweep.command {
                CliCommand::ForkSweep(fs) => {
                    assert_eq!(fs.strategy, expected_cli);
                    assert!(reject_unimplemented_strategy(fs.strategy).is_err());
                }
                _ => panic!("expected fork-sweep"),
            }
        }

        // 2. All 10 new flags parse cleanly on `check` and round-trip through CommonPerturbationArgs.
        let cli_flags = RewindCli::<EmptyExtra>::try_parse_from([
            "rewindjvm",
            "check",
            "--sql-row-shuffle",
            "--detect-fs-case-mismatch",
            "--check-obstruction-freedom",
            "--tz-chaos",
            "--locale-chaos",
            "--fs-chaos",
            "--dns-chaos",
            "--net-record",
            "--net-replay",
            "--propagate-children",
            "--",
            "SampleTest",
        ])
        .unwrap();
        match cli_flags.command {
            CliCommand::Check(c) => {
                assert!(c.perturbations.sql_row_shuffle);
                assert!(c.perturbations.detect_fs_case_mismatch);
                assert!(c.perturbations.check_obstruction_freedom);
                assert!(c.perturbations.tz_chaos);
                assert!(c.perturbations.locale_chaos);
                assert!(c.perturbations.fs_chaos);
                assert!(c.perturbations.dns_chaos);
                assert!(c.perturbations.net_record);
                assert!(c.perturbations.net_replay);
                assert!(c.perturbations.propagate_children);
            }
            _ => panic!("expected check"),
        }

        let common = CommonPerturbationArgs {
            sql_row_shuffle: true,
            detect_fs_case_mismatch: true,
            check_obstruction_freedom: true,
            tz_chaos: true,
            locale_chaos: true,
            fs_chaos: true,
            dns_chaos: true,
            net_record: true,
            net_replay: true,
            propagate_children: true,
            ..CommonPerturbationArgs::default()
        };
        let converted = common.to_perturbation_args(Some(42));
        assert_eq!(converted.test_order_seed, Some(42));
        assert!(converted.sql_row_shuffle);
        assert!(converted.detect_fs_case_mismatch);
        assert!(converted.check_obstruction_freedom);
        assert!(converted.tz_chaos);
        assert!(converted.locale_chaos);
        assert!(converted.fs_chaos);
        assert!(converted.dns_chaos);
        assert!(converted.net_record);
        assert!(converted.net_replay);
        assert!(converted.propagate_children);

        // 3. `--all-deterministic` enables the 3 zero-FP detectors on `with_resolved_perturbations()`
        //    while keeping all 7 opt-in chaos/boundary flags strictly false.
        let cli_det = RewindCli::<EmptyExtra>::try_parse_from([
            "rewindjvm",
            "check",
            "--all-deterministic",
            "--",
            "SampleTest",
        ])
        .unwrap();
        let check_det = match cli_det.command {
            CliCommand::Check(c) => c,
            _ => panic!("expected check"),
        };
        let resolved_args = check_det.with_resolved_perturbations();
        assert!(resolved_args.perturbations.sql_row_shuffle);
        assert!(resolved_args.perturbations.detect_fs_case_mismatch);
        assert!(resolved_args.perturbations.check_obstruction_freedom);
        assert!(!resolved_args.perturbations.tz_chaos);
        assert!(!resolved_args.perturbations.locale_chaos);
        assert!(!resolved_args.perturbations.fs_chaos);
        assert!(!resolved_args.perturbations.dns_chaos);
        assert!(!resolved_args.perturbations.net_record);
        assert!(!resolved_args.perturbations.net_replay);
        assert!(!resolved_args.perturbations.propagate_children);
    }

    #[test]
    fn strategy_help_hides_unimplemented_names_and_seeds_source_sets_exhaustive_budget() {
        use clap::{CommandFactory, FromArgMatches};
        let mut cmd = RewindCli::<EmptyExtra>::command();
        let help = cmd
            .find_subcommand_mut("check")
            .unwrap()
            .render_long_help()
            .to_string();
        assert!(help.contains("surgical"), "{help}");
        assert!(!help.contains("pos:") && !help.contains("trust"), "{help}");

        let parse = |argv: &[&str]| {
            let matches = RewindCli::<EmptyExtra>::command()
                .try_get_matches_from(argv)
                .unwrap();
            let cli = RewindCli::<EmptyExtra>::from_arg_matches(&matches).unwrap();
            let CliCommand::Check(mut c) = cli.command else {
                panic!("expected check");
            };
            c.apply_seeds_source(subcommand_arg_from_command_line(&matches, "check", "seeds"));
            c.seeds
        };
        // Omitted --seeds: exhaustive gets the 256-run budget, other strategies keep 50.
        assert_eq!(parse(&["r", "check", "--strategy", "exhaustive", "--", "T"]), 256);
        assert_eq!(parse(&["r", "check", "--", "T"]), 50);
        // A typed --seeds 50 is honoured as the exhaustive budget (was rewritten to 256).
        assert_eq!(
            parse(&["r", "check", "--strategy", "exhaustive", "--seeds", "50", "--", "T"]),
            50
        );
        assert_eq!(
            parse(&["r", "check", "--strategy", "exhaustive", "--seeds", "7", "--", "T"]),
            7
        );
    }

    #[test]
    fn queue_delay_alias_parses_into_queue_delay_max_ms() {
        let cli = RewindCli::<EmptyExtra>::try_parse_from([
            "rewind",
            "check",
            "--queue-delay",
            "500",
            "--",
            "t.py",
        ])
        .unwrap();
        let CliCommand::Check(c) = cli.command else {
            panic!("expected check");
        };
        assert_eq!(c.perturbations.queue_delay_max_ms, Some(500));
    }

    #[test]
    fn harden_trailing_target_args_and_find_unknown_flag_before_dashdash() {
        use clap::CommandFactory;

        let mut cmd = RewindCli::<EmptyExtra>::command();
        harden_trailing_target_args(&mut cmd);

        // Unknown flag alone before `--` is rejected by clap.
        let err_alone = cmd
            .clone()
            .try_get_matches_from(["rewind", "check", "--bogus-flag-xyz", "--", "t.py"]);
        assert!(err_alone.is_err(), "expected unknown flag before '--' to fail");

        // Unknown flag after a positional target without `--` is rejected either by clap
        // or by `find_unknown_flag_before_dashdash`.
        let raw_after_target: Vec<String> = ["rewind", "check", "MyTest", "--bogus-flag-xyz"]
            .into_iter()
            .map(String::from)
            .collect();
        match cmd.clone().try_get_matches_from(&raw_after_target) {
            Err(_) => {}
            Ok(matches) => {
                let tok = find_unknown_flag_before_dashdash(&cmd, &matches, &raw_after_target);
                assert_eq!(tok.as_deref(), Some("--bogus-flag-xyz"));
                assert_eq!(
                    format_unknown_flag_error("--bogus-flag-xyz"),
                    "unknown flag '--bogus-flag-xyz'; pass target arguments after '--'"
                );
            }
        }

        // Hyphenated target arguments after `--` are accepted and return `None`.
        let raw_after_dashdash: Vec<String> = ["rewind", "check", "--", "-k", "foo"]
            .into_iter()
            .map(String::from)
            .collect();
        let matches = cmd
            .clone()
            .try_get_matches_from(&raw_after_dashdash)
            .expect("target args after '--' must be accepted");
        assert_eq!(
            find_unknown_flag_before_dashdash(&cmd, &matches, &raw_after_dashdash),
            None
        );
    }

    #[test]
    fn surgical_python_target_bci_set_parses_and_validates() {
        let cli = RewindCli::<EmptyExtra>::try_parse_from([
            "rewind",
            "check",
            "--strategy",
            "surgical",
            "--target-bci-set",
            "foo.py:12@4",
            "--",
            "test_sample.py",
        ])
        .unwrap();
        let CliCommand::Check(c) = cli.command else {
            panic!("expected check");
        };
        assert_eq!(c.strategy, CliStrategy::Surgical);
        assert_eq!(c.perturbations.target_bci_set.as_deref(), Some("foo.py:12@4"));
        assert!(validate_cli_strategy(
            c.strategy,
            c.perturbations.target_bci_set.as_deref(),
        )
        .is_ok());

        let missing_err = validate_cli_strategy(CliStrategy::Surgical, None)
            .unwrap_err()
            .to_string();
        assert!(
            missing_err.contains("rewind inspect slice --output-bci-set target-bci.json"),
            "{missing_err}"
        );
        assert!(missing_err.contains("file.py:line@offset"), "{missing_err}");
    }

    #[cfg(unix)]
    #[test]
    fn standalone_parse_handles_non_utf8_os_args_and_json_errors() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let non_utf8_path = OsString::from_vec(b"/tmp/proj-\xff/store".to_vec());
        let ok = RewindCli::<EmptyExtra>::try_parse_from_os_args([
            OsString::from("rewindpy"),
            OsString::from("check"),
            OsString::from("--store"),
            non_utf8_path.clone(),
            OsString::from("--json"),
            OsString::from("--"),
            OsString::from("test_mod.py::test_fn"),
        ])
        .unwrap();
        assert!(raw_args_request_json(&[
            OsString::from("rewindpy"),
            OsString::from("--json"),
            OsString::from("--"),
            non_utf8_path.clone(),
        ]));
        assert!(!raw_args_request_json(&[
            OsString::from("rewindpy"),
            OsString::from("--"),
            OsString::from("--json"),
        ]));
        let CliCommand::Check(c) = ok.command else {
            panic!("expected check");
        };
        assert_eq!(c.store.unwrap().as_os_str(), non_utf8_path.as_os_str());
        assert_eq!(c.target, vec!["test_mod.py::test_fn"]);

        // Non-UTF-8 String-typed target yields a clean exit-2 usage error rather than panicking.
        let utf8_err = RewindCli::<EmptyExtra>::try_parse_from_os_args([
            OsString::from("rewindpy"),
            OsString::from("check"),
            OsString::from("--"),
            non_utf8_path,
        ])
        .unwrap_err();
        assert_eq!(utf8_err.0, 2);

        let err = RewindCli::<EmptyExtra>::try_parse_from_os_args([
            OsString::from("rewindpy"),
            OsString::from("check"),
            OsString::from("--bogus-flag"),
            OsString::from("--json"),
        ])
        .unwrap_err();
        assert_eq!(err.0, 2);
        let rendered = format_json_cli_error(err.0, &err.1).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&rendered).unwrap();
        assert_eq!(parsed["error"]["kind"], "usage_error");
        assert!(parsed["error"]["message"]
            .as_str()
            .unwrap()
            .contains("--bogus-flag"));
        assert_eq!(parsed["next"], serde_json::json!([]));
    }

    #[test]
    fn standalone_try_parse_from_os_args_rejects_misplaced_flags_before_dashdash() {
        for (prog, target) in [("rewindpy", "example.py"), ("rewindjvm", "Example#test")] {
            let err = RewindCli::<EmptyExtra>::try_parse_from_os_args([
                prog, "check", target, "--seeds", "0",
            ])
            .unwrap_err();
            assert_eq!(err.0, 2, "{prog} should return exit code 2");
            assert!(
                err.1.contains("--seeds") && err.1.contains("pass target arguments after '--'"),
                "{prog}: {}",
                err.1
            );
            assert!(!err.2);

            // The same flags before `--` and target after `--` parse cleanly.
            let ok = RewindCli::<EmptyExtra>::try_parse_from_os_args([
                prog, "check", "--seeds", "1", "--", target,
            ])
            .unwrap();
            let CliCommand::Check(c) = ok.command else {
                panic!("expected check");
            };
            assert_eq!(c.seeds, 1);
            assert_eq!(c.target, vec![target]);

            // Hyphenated target arguments after `--` remain allowed even after positional target.
            let ok_after = RewindCli::<EmptyExtra>::try_parse_from_os_args([
                prog, "check", "--", target, "--seeds", "1",
            ])
            .unwrap();
            let CliCommand::Check(c2) = ok_after.command else {
                panic!("expected check");
            };
            assert_eq!(c2.target, vec![target, "--seeds", "1"]);
        }
    }
}
