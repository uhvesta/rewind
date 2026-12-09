mod bisect_diff;
mod bisect_parallel;
mod commands;
mod diff_minimize;
mod pointers;
mod skills;

use bisect_diff::{
    handle_bisect_order, handle_diff_artifacts, BisectOrderArgs, DiffArtifactsArgs,
};
use bisect_parallel::{handle_bisect_parallel, BisectParallelArgs};
use clap::{Parser, Subcommand};
use commands::{
    handle_check_build, handle_check_unified, handle_diagnose, handle_events_unified,
    handle_fork_sweep_unified, handle_fork_unified, handle_jvm_namespace, handle_ls_unified,
    handle_py_namespace, handle_replay_unified, handle_where, CheckBuildArgs, DiagnoseArgs,
    JvmNamespaceArgs, PyNamespaceArgs, UnifiedCheckArgs, UnifiedForkArgs, UnifiedForkSweepArgs,
    UnifiedReplayArgs, WhereArgs,
};
use diff_minimize::{handle_diff_runs, handle_minimize, DiffRunsArgs, MinimizeArgs};
use rewind_cli_common::cli::{EventsArgs, LsArgs};
use skills::{
    handle_install_gradle, handle_install_skills, handle_uninstall_skills, InstallGradleArgs,
    InstallSkillsArgs, UninstallSkillsArgs,
};

const TOP_LEVEL_AFTER_HELP: &str = "\
4-Step Investigation Workflow (follow `next:` pointers emitted by every command):
  1. diagnose      Triage failed Gradle builds or JUnit XMLs   (`rewind diagnose --dir .`)
  2. check         Search deterministic schedules for a bug   (`rewind check -- <target>`)
  3. where         Inspect threads/locks/sleep at decidingStep (`rewind where <run_id>`)
  4. replay/fork   Verify SHA-256 eventHash or branch schedule (`rewind replay` / `rewind fork`)
     fork-sweep    Sweep fork points across `[from, to]`      (`rewind fork-sweep <run_id> --from A --to B`)

Explicit Runtime Namespaces:
  rewind jvm <check|replay|fork|fork-sweep|where|events|ls> ...
  rewind py  <check|replay|fork|fork-sweep|where|events|ls> ...

Gradle, Bisection, Minimization & Diffs:
  rewind check-build -- <tasks...>            Detect flaky Gradle task-order dependencies
  rewind bisect-order -- <tests...>           Delta-debug test-order pollution into minimal pair
  rewind bisect-parallel -- <tests...>        Delta-debug parallel test collisions into minimal pair
  rewind minimize <run_id>                    Delta-debug failing schedule into minimal switches
  rewind diff-runs <runA> <runB>              Pinpoint first canonical divergence between two runs
  rewind diff-artifacts <pathA> <pathB>       Diff ZIP/JAR/WHL archives, files, or directories
  rewind install-gradle                       Extract Gradle plugin JARs & init scripts to ~/.rewind
  rewind install-skills [--target all|...]    Interactive terminal-only plugin & skill installer
  rewind uninstall-plugin [--target all|...]  Interactive terminal-only plugin uninstaller";

#[derive(Debug, Parser)]
#[command(
    name = "rewind",
    version,
    about = "Unified deterministic concurrency debugger for JVM, Gradle, and Python",
    after_help = TOP_LEVEL_AFTER_HELP
)]
struct RewindUnifiedCli {
    #[command(subcommand)]
    command: RewindCommand,
}

#[derive(Debug, Subcommand)]
enum RewindCommand {
    /// Triage failed Gradle builds or JUnit XML results into next commands.
    #[command(after_help = "\
Examples:
  rewind diagnose
  rewind diagnose --dir examples/jvm-gradle-project --json")]
    Diagnose(DiagnoseArgs),

    /// Search deterministic schedules (`pct`/`random`/`wakeup`/`pct-sync`/`conflict`) and localize decidingStep.
    #[command(after_help = "\
Examples:
  rewind check --seeds 50 -- tests/test_counter.py::test_counter_buggy
  rewind check --runtime jvm --cp build/classes/java/test --junit --seeds 50 -- com.example.MyTest#myTest")]
    Check(UnifiedCheckArgs),

    /// Reconstruct thread/lock/blocked/sleeping state at a step (defaults to failure step).
    #[command(after_help = "\
Examples:
  rewind where a1b2c3d4
  rewind where a1b2c3d4 --step 14 --json")]
    Where(WhereArgs),

    /// Query canonical execution events recorded for a run.
    #[command(after_help = "\
Examples:
  rewind events a1b2c3d4 --from 10 --to 30
  rewind events a1b2c3d4 --tid T1 --kind SYNC_BLOCK")]
    Events(EventsArgs),

    /// Deterministically replay a recorded run and verify exact SHA-256 eventHash parity.
    #[command(after_help = "\
Examples:
  rewind replay a1b2c3d4
  rewind replay a1b2c3d4 --json")]
    Replay(UnifiedReplayArgs),

    /// Replay through `<STEP>`, then explore a new schedule from `<STEP> + 1`.
    #[command(after_help = "\
Examples:
  rewind fork a1b2c3d4 14 --seed 1
  rewind fork a1b2c3d4 --from 14 --seed 2")]
    Fork(UnifiedForkArgs),

    /// Sweep fork steps across `[from, to]` to surface suffix failures.
    #[command(after_help = "\
Examples:
  rewind fork-sweep a1b2c3d4 --from 10 --to 30
  rewind fork-sweep a1b2c3d4 --from 10 --to 30 --stride 2 --seeds 3 --strategy pct-sync --keep-going")]
    ForkSweep(UnifiedForkSweepArgs),

    /// Run Level 2 Gradle task-order shuffling and pinpoint conflicting task pairs.
    #[command(after_help = "\
Examples:
  rewind check-build --dir examples/jvm-gradle-project --seeds 10 -- :sub-a:gen :sub-b:use")]
    CheckBuild(CheckBuildArgs),

    /// Delta-debug test-order pollution into a minimal `(polluter, victim)` pair.
    #[command(after_help = "\
Examples:
  rewind bisect-order -- test_a test_b test_c
  rewind bisect-order --runtime jvm --junit --victim com.example.T#victim -- com.example.T#p1 com.example.T#victim")]
    BisectOrder(BisectOrderArgs),

    /// Delta-debug parallel test collisions into a minimal colliding pair.
    #[command(after_help = "\
Examples:
  rewind bisect-parallel --jobs 2 -- test_a test_b test_c
  rewind bisect-parallel --runtime jvm --junit --jobs 4 -- com.example.A#t1 com.example.B#t2")]
    BisectParallel(BisectParallelArgs),

    /// Delta-debug a failing schedule into a minimal set of context switches.
    #[command(after_help = "\
Examples:
  rewind minimize a1b2c3d4
  rewind minimize a1b2c3d4 --max-runs 100 --json")]
    Minimize(MinimizeArgs),

    /// Diff two recorded runs side-by-side to pinpoint first canonical divergence.
    #[command(after_help = "\
Examples:
  rewind diff-runs a1b2c3d4 e5f67890
  rewind diff-runs a1b2c3d4 e5f67890 --context 10 --json")]
    DiffRuns(DiffRunsArgs),

    /// Compare two build artifacts (ZIP/JAR/WHL archives, files, or directories) deterministically.
    #[command(after_help = "\
Examples:
  rewind diff-artifacts build/libs/a.jar build/libs/b.jar
  rewind diff-artifacts dist/run1 dist/run2 --json")]
    DiffArtifacts(DiffArtifactsArgs),

    /// List recorded runs across `.rewind-rt/runs`, `.rewind/runs`, and `build/reports/rewind/runs`.
    #[command(after_help = "\
Examples:
  rewind ls
  rewind ls --status fail --limit 20 --json")]
    Ls(LsArgs),

    /// Explicit JVM runtime commands (`rewind jvm check`, `rewind jvm replay`, ...).
    #[command(after_help = "\
Examples:
  rewind jvm check --cp build/classes --junit --seeds 50 -- com.example.MyTest#myTest
  rewind jvm replay a1b2c3d4")]
    Jvm(JvmNamespaceArgs),

    /// Explicit Python runtime commands (`rewind py check`, `rewind py replay`, ...).
    #[command(after_help = "\
Examples:
  rewind py check --seeds 50 -- tests/test_counter.py::test_buggy
  rewind py replay a1b2c3d4")]
    Py(PyNamespaceArgs),

    /// Human-only interactive installer for Antigravity, Copilot CLI, and Claude Code plugin bundles.
    #[command(
        visible_alias = "install-plugin",
        after_help = "\
Examples (must be run interactively in a human terminal):
  rewind install-skills
  rewind install-plugin --target claude --without-gradle
  rewind install-plugin --target all --with-gradle"
    )]
    InstallSkills(InstallSkillsArgs),

    /// Human-only interactive uninstaller for Rewind plugin bundles.
    #[command(
        visible_alias = "uninstall-skills",
        after_help = "\
Examples (must be run interactively in a human terminal):
  rewind uninstall-plugin
  rewind uninstall-plugin --target copilot"
    )]
    UninstallPlugin(UninstallSkillsArgs),

    /// Extract embedded Gradle plugin JARs and init scripts into `~/.rewind` (or `--dir`).
    #[command(after_help = "\
Examples:
  rewind install-gradle
  rewind install-gradle --dir /opt/rewind")]
    InstallGradle(InstallGradleArgs),
}

fn dispatch(cli: RewindUnifiedCli) -> anyhow::Result<i32> {
    match cli.command {
        RewindCommand::Diagnose(args) => handle_diagnose(&args),
        RewindCommand::Check(args) => handle_check_unified(&args),
        RewindCommand::Where(args) => handle_where(&args),
        RewindCommand::Events(args) => handle_events_unified(&args),
        RewindCommand::Replay(args) => handle_replay_unified(&args),
        RewindCommand::Fork(args) => handle_fork_unified(&args),
        RewindCommand::ForkSweep(args) => handle_fork_sweep_unified(&args),
        RewindCommand::CheckBuild(args) => handle_check_build(&args),
        RewindCommand::BisectOrder(args) => handle_bisect_order(&args),
        RewindCommand::BisectParallel(args) => handle_bisect_parallel(&args),
        RewindCommand::Minimize(args) => handle_minimize(&args),
        RewindCommand::DiffRuns(args) => handle_diff_runs(&args),
        RewindCommand::DiffArtifacts(args) => handle_diff_artifacts(&args),
        RewindCommand::Ls(args) => handle_ls_unified(&args),
        RewindCommand::Jvm(args) => handle_jvm_namespace(&args),
        RewindCommand::Py(args) => handle_py_namespace(&args),
        RewindCommand::InstallSkills(args) => handle_install_skills(&args),
        RewindCommand::UninstallPlugin(args) => handle_uninstall_skills(&args),
        RewindCommand::InstallGradle(args) => handle_install_gradle(&args),
    }
}

fn main() {
    let cli = RewindUnifiedCli::parse();
    let code = match dispatch(cli) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("error: {err:#}");
            1
        }
    };
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_parses_all_subcommands_and_aliases() {
        RewindUnifiedCli::command().debug_assert();

        let p1 = RewindUnifiedCli::try_parse_from([
            "rewind",
            "check",
            "--runtime",
            "jvm",
            "--cp",
            "build/classes",
            "--junit",
            "--seeds",
            "10",
            "--",
            "com.example.MyTest#testRace",
        ])
        .unwrap();
        assert!(matches!(p1.command, RewindCommand::Check(_)));

        let p2 = RewindUnifiedCli::try_parse_from([
            "rewind",
            "jvm",
            "check",
            "--cp",
            "build/classes",
            "--junit",
            "--",
            "com.example.MyTest#testRace",
        ])
        .unwrap();
        assert!(matches!(p2.command, RewindCommand::Jvm(_)));

        let p3 = RewindUnifiedCli::try_parse_from([
            "rewind",
            "py",
            "replay",
            "abcd1234",
        ])
        .unwrap();
        assert!(matches!(p3.command, RewindCommand::Py(_)));

        let p4 = RewindUnifiedCli::try_parse_from([
            "rewind",
            "events",
            "abcd1234",
            "--tid",
            "T1",
            "--from",
            "1",
            "--to",
            "20",
        ])
        .unwrap();
        assert!(matches!(p4.command, RewindCommand::Events(_)));

        let p5 = RewindUnifiedCli::try_parse_from([
            "rewind",
            "install-plugin",
            "--target",
            "claude",
            "--without-gradle",
            "--only",
            "debug",
        ])
        .unwrap();
        assert!(matches!(p5.command, RewindCommand::InstallSkills(_)));

        let p6 = RewindUnifiedCli::try_parse_from([
            "rewind",
            "uninstall-skills",
            "--target",
            "copilot",
        ])
        .unwrap();
        assert!(matches!(p6.command, RewindCommand::UninstallPlugin(_)));

        let p7 = RewindUnifiedCli::try_parse_from([
            "rewind",
            "bisect-order",
            "--runtime",
            "python",
            "--test-order-seed",
            "42",
            "--victim",
            "test_victim",
            "--clock-chaos",
            "--max-runs",
            "25",
            "--",
            "test_a",
            "test_victim",
        ])
        .unwrap();
        assert!(matches!(p7.command, RewindCommand::BisectOrder(_)));

        let p8 = RewindUnifiedCli::try_parse_from([
            "rewind",
            "diff-artifacts",
            "a.jar",
            "b.jar",
            "--max-entries",
            "20",
            "--json",
        ])
        .unwrap();
        assert!(matches!(p8.command, RewindCommand::DiffArtifacts(_)));

        let p9 = RewindUnifiedCli::try_parse_from([
            "rewind",
            "fork-sweep",
            "a1b2c3d4",
            "--from",
            "10",
            "--to",
            "30",
            "--stride",
            "2",
            "--seeds",
            "3",
            "--seed",
            "5",
            "--strategy",
            "pct-sync",
            "--keep-going",
            "--jobs",
            "2",
            "--json",
        ])
        .unwrap();
        assert!(matches!(p9.command, RewindCommand::ForkSweep(_)));

        let p10 = RewindUnifiedCli::try_parse_from([
            "rewind",
            "diff-runs",
            "abcd1111",
            "efgh2222",
            "--context",
            "3",
            "--json",
        ])
        .unwrap();
        assert!(matches!(p10.command, RewindCommand::DiffRuns(_)));

        let p11 = RewindUnifiedCli::try_parse_from([
            "rewind",
            "minimize",
            "abcd1111",
            "--max-runs",
            "40",
            "--runtime",
            "python",
            "--json",
        ])
        .unwrap();
        assert!(matches!(p11.command, RewindCommand::Minimize(_)));

        let p12 = RewindUnifiedCli::try_parse_from([
            "rewind",
            "bisect-parallel",
            "--jobs",
            "4",
            "--max-runs",
            "80",
            "--strategy",
            "conflict",
            "--clock-chaos",
            "--clock-epoch",
            "leap_day",
            "--listdir-shuffle",
            "--hermetic-fs",
            "--fail-on-unhermetic-fs",
            "--scrub-env",
            "--gc-chaos",
            "--test-order-seed",
            "7",
            "--check-state-leak",
            "--detect-subprocess",
            "--detect-lock-cycles",
            "--detect-races",
            "--check-resource-leaks",
            "--cancel-chaos",
            "--seed-entropy",
            "--json",
            "--",
            "test_a",
            "test_b",
        ])
        .unwrap();
        assert!(matches!(p12.command, RewindCommand::BisectParallel(_)));

        let p13 = RewindUnifiedCli::try_parse_from([
            "rewind",
            "check",
            "--strategy",
            "conflict",
            "--clock-epoch",
            "y2038",
            "--detect-races",
            "--detect-lock-cycles",
            "--check-state-leak",
            "--detect-subprocess",
            "--check-resource-leaks",
            "--cancel-chaos",
            "--seed-entropy",
            "--",
            "tests/test_race.py::test_x",
        ])
        .unwrap();
        assert!(matches!(p13.command, RewindCommand::Check(_)));
    }
}
