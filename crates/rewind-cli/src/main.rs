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

const TOP_LEVEL_LONG_ABOUT: &str = "\
Unified deterministic concurrency debugger for JVM, Gradle, and Python.

Intent & Outcome:
  Turn flaky concurrent tests, race conditions, deadlocks, virtual-clock bugs,
  test-order pollution, and order-dependent Gradle builds into reproducible
  failures with localized root causes and verified fixes. Every command emits
  `next:` pointers (and `\"next\"` arrays with `--json`) guiding your next step.

How It Works:
  Rewind operates in two layers. Layer 0 performs passive observation—capturing
  Gradle failure reports (`diagnose`) and flagging latent lock-order inversions
  (Goodlock via `--detect-lock-cycles`), unsynchronized memory conflicts (lockset
  via `--detect-races`), and resource/subprocess leaks without perturbing order.
  Layer 1 executes runs under a single cooperative scheduler token controlling
  interleavings (`pct`, `pct-sync`, `wakeup`, `conflict`, `starve`, `random`
  with PCT auto-calibration), synchronization, virtual clocks, PRNG/entropy
  seeds, and opt-in chaos modes (`--spurious-wakeups`, `--stale-reads`,
  `--timeout-chaos`, `--interrupt-chaos`), recording SHA-256-verified
  `events.jsonl` and `schedule.bin` traces for exact replay, `decidingStep`
  localization, `ddmin` minimization/bisection, and diffing.";

const TOP_LEVEL_AFTER_HELP: &str = "\
Investigation Workflow (follow `next:` pointers emitted by every command):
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
  rewind uninstall-plugin [--target all|...]  Interactive terminal-only plugin uninstaller

Examples:
  rewind diagnose --dir .
  rewind check --seeds 50 -- tests/test_counter.py::test_counter_buggy
  rewind where a1b2c3d4";

#[derive(Debug, Parser)]
#[command(
    name = "rewind",
    version,
    about = "Unified deterministic concurrency debugger for JVM, Gradle, and Python",
    long_about = TOP_LEVEL_LONG_ABOUT,
    after_help = TOP_LEVEL_AFTER_HELP
)]
struct RewindUnifiedCli {
    #[command(subcommand)]
    command: RewindCommand,
}

#[derive(Debug, Subcommand)]
enum RewindCommand {
    /// Triage failed Gradle builds or JUnit XML results into next commands.
    #[command(
        long_about = "\
Intent & Outcome:
  Triage failed Gradle builds or JUnit XML test suites into deduplicated task and
  test failures, truncated stack traces, and actionable `next:` pointers (`rewind check`
  for failed tests, `rewind check-build` for non-test task failures).

How It Works:
  Performs Layer 0 passive analysis by reading `build/reports/rewind/failure-report.json`
  (written by `dev.rewind.diagnose` when applied) and scanning `**/build/test-results/**/TEST-*.xml`
  across plain or instrumented Gradle builds without re-running tasks.",
        after_help = "\
Examples:
  rewind diagnose
  rewind diagnose --dir examples/jvm-gradle-project --json
  rewind diagnose --report build/reports/rewind/failure-report.json --max-stack-frames 25"
    )]
    Diagnose(DiagnoseArgs),

    /// Search deterministic schedules (`pct`/`pct-sync`/`wakeup`/`conflict`/`starve`/`random`/`all`) and localize decidingStep.
    #[command(
        long_about = "\
Intent & Outcome:
  Search deterministic thread schedules across multiple seeds to reproduce intermittent
  concurrency, timing, or ordering bugs, recording failing `run_id`s, `decidingStep`
  (or `decidingRange`), and `next:` pointers to `rewind where`.

How It Works:
  Runs threads under a single cooperative scheduler token using `pct`, `pct-sync`,
  `wakeup`, `conflict`, `starve`, `random`, or `all` (deterministic portfolio cycling
  `pct`, `wakeup`, `pct-sync`, `conflict`, `starve` with seed-0 `pctHorizon` and
  `conflictSites` calibration), virtual clocks (`Thread.sleep` / `time.sleep`), and
  optional Layer 0 passive detectors (`--detect-lock-cycles` Goodlock, `--detect-races`
  lockset) plus chaos perturbations (`--spurious-wakeups`, `--stale-reads`,
  `--timeout-chaos`, `--interrupt-chaos`, `--cancel-chaos`, `--clock-chaos`).
  Use `--all-deterministic` to enable the deterministic strategy portfolio plus all
  zero-false-positive detectors (`--spurious-wakeups`, `--stale-reads`,
  `--listdir-shuffle`, `--detect-lock-cycles`, `--detect-races`, `--check-state-leak`)
  without adversarial fault injection. Multi-seed `pct` / `pct-sync` / `conflict` /
  `all` batches auto-calibrate `pctHorizon` from seed 0 and binary-search `decidingStep`
  on the first failure.",
        after_help = "\
Examples:
  rewind check --seeds 50 -- tests/test_counter.py::test_counter_buggy
  rewind check --strategy all --seeds 50 -- tests/test_counter.py::test_counter_buggy
  rewind check --all-deterministic --seeds 50 -- tests/test_counter.py::test_counter_buggy
  rewind check --runtime jvm --cp build/classes/java/test --junit --seeds 50 -- com.example.MyTest#myTest
  rewind check --strategy pct-sync --detect-lock-cycles --detect-races --seeds 200 -- tests/test_lock.py::test_pair"
    )]
    Check(UnifiedCheckArgs),

    /// Reconstruct thread/lock/blocked/sleeping state at a step (defaults to failure step).
    #[command(
        long_about = "\
Intent & Outcome:
  Reconstruct exact per-thread execution state (`runnable`, `blocked`, `sleeping`,
  `finished`), held resources, waited-on resources, last source location, and
  surrounding events at a step (defaulting to the failure step), emitting `next:`
  pointers to `events`, `fork`, or `replay`.

How It Works:
  Streams canonical `events.jsonl` from the resolved run store (`.rewind-rt/runs`,
  `.rewind/runs`, or `build/reports/rewind/runs`) and folds thread and lock state
  transitions deterministically up to `--step` without re-executing the target.",
        after_help = "\
Examples:
  rewind where a1b2c3d4
  rewind where a1b2c3d4 --step 14 --context-window 8
  rewind where a1b2c3d4 --step 14 --json"
    )]
    Where(WhereArgs),

    /// Query canonical execution events recorded for a run.
    #[command(
        long_about = "\
Intent & Outcome:
  Query canonical execution events recorded for a run using bounded step-range,
  thread, and event-kind filters, producing a focused event timeline and `next:`
  pointers to `where` or `replay`.

How It Works:
  Streams the run's recorded `events.jsonl` trace and filters canonical records
  in-memory by `[--from, --to]`, `--thread`/`--tid`, and `--kind` (e.g. `MEM_READ`,
  `MEM_WRITE`, `SYNC_BLOCK`, `LOCK_ACQUIRE`, `SLEEP`) without re-running the test.",
        after_help = "\
Examples:
  rewind events a1b2c3d4 --from 10 --to 30
  rewind events a1b2c3d4 --tid T1 --kind SYNC_BLOCK
  rewind events a1b2c3d4 --kind MEM_WRITE --json"
    )]
    Events(EventsArgs),

    /// Deterministically replay a recorded run and verify exact SHA-256 eventHash parity.
    #[command(
        long_about = "\
Intent & Outcome:
  Deterministically re-execute a recorded run and verify exact SHA-256 `eventHash`
  parity (`identical=true` or `divergence` diagnostics), surfacing leaked wall clocks,
  unmanaged I/O, or external state with `next:` pointers.

How It Works:
  Replays the exact scheduling decisions stored in `schedule.bin` under the same
  cooperative runtime configuration, computes the canonical `events.jsonl` SHA-256
  `eventHash`, and compares it step-by-step against the parent run.",
        after_help = "\
Examples:
  rewind replay a1b2c3d4
  rewind replay a1b2c3d4 --json
  rewind replay a1b2c3d4 --runtime jvm --cp build/classes/java/test"
    )]
    Replay(UnifiedReplayArgs),

    /// Replay through `<STEP>`, then explore a new schedule (`pct`/`pct-sync`/`wakeup`/`conflict`/`starve`/`random`) from `<STEP> + 1`.
    #[command(
        long_about = "\
Intent & Outcome:
  Deterministically replay a parent run through `<STEP>`, then branch onto a new
  schedule from `<STEP> + 1` to test counterfactual interleavings and produce a
  child `run_id` with `next:` pointers to `where` or `diff-runs`.

How It Works:
  Feeds the recorded prefix `[0..STEP]` from the parent's `schedule.bin` verbatim
  into the cooperative scheduler, then switches to `--seed` and `--strategy`
  (`pct`, `pct-sync`, `wakeup`, `conflict`, `starve`, or `random`) at `<STEP> + 1`
  while preserving the parent run's virtual clock, RNG continuity, and opt-in chaos
  modes (including `--spurious-wakeups`, `--stale-reads`, `--timeout-chaos`,
  `--interrupt-chaos`).",
        after_help = "\
Examples:
  rewind fork a1b2c3d4 14 --seed 1
  rewind fork a1b2c3d4 --from 14 --seed 2 --strategy pct-sync
  rewind fork a1b2c3d4 14 --seed 0 --json"
    )]
    Fork(UnifiedForkArgs),

    /// Sweep fork steps across `[from, to]` using `wakeup`/`pct`/`pct-sync`/`conflict`/`starve`/`random` to surface suffix failures.
    #[command(
        long_about = "\
Intent & Outcome:
  Sweep counterfactual fork points across `[--from, --to]` to surface nearby suffix
  failures or map the passing/failing boundary, emitting failing fork `run_id`s
  and `next:` pointers.

How It Works:
  Iterates steps from `--from` to `--to` by `--stride` (optionally in parallel
  via `--jobs`), replaying each prefix from `schedule.bin` and exploring `--seeds`
  suffix schedules per step using `--strategy` (`wakeup` by default, or `pct`,
  `pct-sync`, `conflict`, `starve`, `random`) while inheriting the parent run's
  opt-in chaos modes (including `--spurious-wakeups`, `--stale-reads`,
  `--timeout-chaos`, `--interrupt-chaos`).",
        after_help = "\
Examples:
  rewind fork-sweep a1b2c3d4 --from 10 --to 30
  rewind fork-sweep a1b2c3d4 --from 10 --to 30 --stride 2 --seeds 3 --strategy pct-sync --keep-going
  rewind fork-sweep a1b2c3d4 --from 0 --to 50 --jobs 4 --json"
    )]
    ForkSweep(UnifiedForkSweepArgs),

    /// Run Level 2 Gradle task-order shuffling and pinpoint conflicting task pairs.
    #[command(
        long_about = "\
Intent & Outcome:
  Detect order-dependent Gradle task failures and nondeterministic build outputs
  across shuffled task graphs, reporting `conflicting_task_pairs`, `output_variants`,
  and `next:` pointers to `diff-artifacts`.

How It Works:
  Executes `./gradlew` across `--seeds` task-order permutations using `SplitMix64`
  cycle-free `mustRunAfter` constraints (preserving all `dependsOn` edges, running
  with `--rerun-tasks --no-build-cache`) and SHA-256-hashes `--output-file` targets
  to correlate pass/fail or output-hash conflicts with earlier/later task pairs.",
        after_help = "\
Examples:
  rewind check-build --dir examples/jvm-gradle-project --seeds 10 -- :sub-a:gen :sub-b:use
  rewind check-build --seeds 10 --output-file build/libs/app.jar --stop-on-conflict -- assemble
  rewind check-build --dir . --seeds 10 --json -- check"
    )]
    CheckBuild(CheckBuildArgs),

    /// Delta-debug test-order pollution into a minimal `(polluter, victim)` pair.
    #[command(
        long_about = "\
Intent & Outcome:
  Delta-debug test-order pollution across an ordered test sequence into a minimal
  `(polluter, victim)` pair (or minimal failing prefix), retaining the minimal
  failing `run_id` with `next:` pointers to `where` or `diff-runs`.

How It Works:
  Uses binary search to isolate the earliest failing prefix (or skips straight to
  `--victim`) and applies Zeller & Hildebrandt's `ddmin` algorithm to prune unrelated
  tests while preserving order, deleting ephemeral intermediate/passing runs.",
        after_help = "\
Examples:
  rewind bisect-order -- test_a test_b test_c
  rewind bisect-order --test-order-seed 42 --max-runs 50 -- tests/test_suite.py::test_1 tests/test_suite.py::test_2
  rewind bisect-order --runtime jvm --junit --victim com.example.T#victim -- com.example.T#p1 com.example.T#victim"
    )]
    BisectOrder(BisectOrderArgs),

    /// Delta-debug parallel test collisions into a minimal colliding pair.
    #[command(
        long_about = "\
Intent & Outcome:
  Delta-debug parallel test collisions (shared files, ports, globals, or static
  state) into a minimal colliding pair or subset, retaining the failing `run_id`s
  and `next:` pointers.

How It Works:
  Evaluates candidate test subsets concurrently across `--jobs` worker threads under
  Rewind scheduling and applies `ddmin` subset reduction until no smaller subset
  reproduces the parallel collision, cleaning up ephemeral runs.",
        after_help = "\
Examples:
  rewind bisect-parallel --jobs 2 -- test_a test_b test_c
  rewind bisect-parallel --jobs 4 --max-runs 80 -- tests/test_a.py::test_1 tests/test_b.py::test_2
  rewind bisect-parallel --runtime jvm --junit --jobs 4 -- com.example.A#t1 com.example.B#t2"
    )]
    BisectParallel(BisectParallelArgs),

    /// Delta-debug a failing schedule into a minimal set of context switches.
    #[command(
        long_about = "\
Intent & Outcome:
  Shrink a failing multi-threaded schedule into a minimal set of context switches
  that still triggers the failure, emitting `minimized_run_id`, `minimal_switch_points`,
  and `next:` pointers to `where` or `diff-runs`.

How It Works:
  Groups consecutive same-thread steps from the parent `schedule.bin` into blocks
  and runs `ddmin` / greedy switch-block elimination within `--max-runs` until every
  remaining context switch is required to reproduce the failure.",
        after_help = "\
Examples:
  rewind minimize a1b2c3d4
  rewind minimize a1b2c3d4 --max-runs 100 --json
  rewind minimize a1b2c3d4 --runtime jvm --cp build/classes/java/test"
    )]
    Minimize(MinimizeArgs),

    /// Diff two recorded runs side-by-side to pinpoint first canonical divergence.
    #[command(
        long_about = "\
Intent & Outcome:
  Compare two recorded runs side-by-side (such as passing vs. failing, or parent vs.
  diverged replay) to pinpoint the first canonical event divergence, lock/field/clock
  deltas, and `next:` pointers to `where` or `events`.

How It Works:
  Loads `events.jsonl` for both runs from the run store, aligns canonical events
  step-by-step to locate the first differing event and fields, and summarizes lock
  contention, memory access counts, and virtual-clock jumps around the divergence.",
        after_help = "\
Examples:
  rewind diff-runs a1b2c3d4 e5f67890
  rewind diff-runs a1b2c3d4 e5f67890 --context 10 --json
  rewind diff-runs a1b2c3d4 e5f67890 --store .rewind/runs"
    )]
    DiffRuns(DiffRunsArgs),

    /// Compare two build artifacts (ZIP/JAR/WHL archives, files, or directories) deterministically.
    #[command(
        long_about = "\
Intent & Outcome:
  Compare two build artifacts (ZIP/JAR/WHL archives, regular files, or directories)
  to pinpoint non-reproducible entries, digest mismatches, or missing/extra entries,
  emitting deterministic entry diffs and `next:` pointers.

How It Works:
  Parses ZIP/JAR/WHL central directories and inflates entries in pure Rust (or walks
  files/directories), comparing entry names, uncompressed SHA-256 digests, IEEE
  CRC-32 values, and byte sizes up to `--max-entries`.",
        after_help = "\
Examples:
  rewind diff-artifacts build/libs/a.jar build/libs/b.jar
  rewind diff-artifacts dist/run1 dist/run2 --max-entries 100 --json
  rewind diff-artifacts dist/pkg-1.whl dist/pkg-2.whl"
    )]
    DiffArtifacts(DiffArtifactsArgs),

    /// List recorded runs across `.rewind-rt/runs`, `.rewind/runs`, and `build/reports/rewind/runs`.
    #[command(
        long_about = "\
Intent & Outcome:
  List recorded runs with status, strategy, seed, step count, and target summary to
  locate existing failures (`fail`, `deadlock`, `timeout`, `unmanaged_error`,
  `divergence`) and their `run_id`s.

How It Works:
  Scans Rewind run stores (`.rewind-rt/runs`, `.rewind/runs`, and
  `build/reports/rewind/runs`, or `--store`), reads `run.json` metadata sorted
  newest-first, and filters by `--status`, `--target`, and `--limit`.",
        after_help = "\
Examples:
  rewind ls
  rewind ls --status fail --limit 20
  rewind ls --target CounterTest --json"
    )]
    Ls(LsArgs),

    /// Explicit JVM runtime commands (`rewind jvm check`, `rewind jvm replay`, ...).
    #[command(
        long_about = "\
Intent & Outcome:
  Run Rewind commands (`check`, `replay`, `fork`, `fork-sweep`, `where`, `events`,
  `ls`) explicitly against the JVM runtime when target inference is ambiguous or
  JVM flags (`--cp`, `--junit`, `--agent-jar`, `--jvm-arg`) are needed.

How It Works:
  Selects `JvmBackend` directly and attaches the ASM bytecode agent (`rewind-agent-all.jar`)
  to intercept monitors, `java.util.concurrent` locks/atomics, virtual time, PRNGs,
  and threads under Rewind's cooperative scheduler.",
        after_help = "\
Examples:
  rewind jvm check --cp build/classes/java/test --junit --seeds 50 -- com.example.MyTest#myTest
  rewind jvm replay a1b2c3d4
  rewind jvm where a1b2c3d4 --step 14"
    )]
    Jvm(JvmNamespaceArgs),

    /// Explicit Python runtime commands (`rewind py check`, `rewind py replay`, ...).
    #[command(
        long_about = "\
Intent & Outcome:
  Run Rewind commands (`check`, `replay`, `fork`, `fork-sweep`, `where`, `events`,
  `ls`) explicitly against the Python runtime when target inference is ambiguous or
  Python flags (`--python`, `--venv`, `--runner`, `--preempt-on`) are needed.

How It Works:
  Selects `PythonBackend` directly and instruments `threading`, `asyncio`/futures,
  `time.sleep`/clocks, and `random`/`os.urandom` via `sys.settrace` / `sys.monitoring`
  line or opcode hooks under Rewind's cooperative scheduler.",
        after_help = "\
Examples:
  rewind py check --seeds 50 -- tests/test_counter.py::test_buggy
  rewind py check --venv .venv --preempt-on opcode --seeds 50 -- tests/test_race.py
  rewind py replay a1b2c3d4"
    )]
    Py(PyNamespaceArgs),

    /// Human-only interactive installer for Antigravity, Copilot CLI, and Claude Code plugin bundles.
    #[command(
        visible_alias = "install-plugin",
        long_about = "\
Intent & Outcome:
  Interactively install Rewind skills, MCP server configs, and optional Gradle
  plugin bundles into human agent hosts (Antigravity, Copilot CLI, Claude Code).

How It Works:
  Verifies an interactive human TTY (refusing non-TTY or agent environments) and
  writes embedded skill files, MCP configs, and optionally `~/.rewind/` Gradle JARs
  and init scripts for the selected `--target`.",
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
        long_about = "\
Intent & Outcome:
  Interactively remove Rewind plugin bundles, skills, and MCP registrations from
  Antigravity, Copilot CLI, and/or Claude Code.

How It Works:
  Verifies an interactive human TTY (refusing non-TTY or agent environments) and
  deletes installed Rewind skill/plugin directories and MCP entries for `--target`.",
        after_help = "\
Examples (must be run interactively in a human terminal):
  rewind uninstall-plugin
  rewind uninstall-plugin --target copilot
  rewind uninstall-plugin --target all"
    )]
    UninstallPlugin(UninstallSkillsArgs),

    /// Extract embedded Gradle plugin JARs and init scripts into `~/.rewind` (or `--dir`).
    #[command(
        long_about = "\
Intent & Outcome:
  Extract Rewind's embedded Gradle plugin JARs (`rewind-agent-all.jar`,
  `rewind-gradle-plugin.jar`, `rewind-diagnose-plugin.jar`) and init scripts into
  `~/.rewind` (or `--dir`) for local or external Gradle builds.

How It Works:
  Unpacks compile-time-embedded JAR artifacts and `rewind-init.gradle.kts` /
  `rewind-diagnose-init.gradle.kts` from the `rewind` binary into `<dir>/lib/` and
  `<dir>/gradle/`.",
        after_help = "\
Examples:
  rewind install-gradle
  rewind install-gradle --dir /opt/rewind
  ./gradlew rewindCheck -I ~/.rewind/gradle/rewind-init.gradle.kts"
    )]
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
            "--spurious-wakeups",
            "--stale-reads",
            "--timeout-chaos",
            "--interrupt-chaos",
            "--",
            "tests/test_race.py::test_x",
        ])
        .unwrap();
        assert!(matches!(p13.command, RewindCommand::Check(_)));

        let p14 = RewindUnifiedCli::try_parse_from([
            "rewind",
            "check",
            "--strategy",
            "starve",
            "--spurious-wakeups",
            "--stale-reads",
            "--timeout-chaos",
            "--interrupt-chaos",
            "--",
            "tests/test_starve.py::test_x",
        ])
        .unwrap();
        match p14.command {
            RewindCommand::Check(c) => {
                assert_eq!(c.check.strategy, rewind_cli_common::cli::CliStrategy::Starve);
                assert!(c.check.perturbations.spurious_wakeups);
                assert!(c.check.perturbations.stale_reads);
                assert!(c.check.perturbations.timeout_chaos);
                assert!(c.check.perturbations.interrupt_chaos);
            }
            _ => panic!("expected check"),
        }

        let p15 = RewindUnifiedCli::try_parse_from([
            "rewind",
            "fork",
            "abcd1234",
            "10",
            "--strategy",
            "starve",
        ])
        .unwrap();
        match p15.command {
            RewindCommand::Fork(f) => {
                assert_eq!(
                    f.fork.strategy,
                    Some(rewind_cli_common::cli::CliStrategy::Starve)
                );
            }
            _ => panic!("expected fork"),
        }

        let p16 = RewindUnifiedCli::try_parse_from([
            "rewind",
            "fork-sweep",
            "abcd1234",
            "--from",
            "0",
            "--to",
            "20",
            "--strategy",
            "starve",
        ])
        .unwrap();
        match p16.command {
            RewindCommand::ForkSweep(fs) => {
                assert_eq!(
                    fs.sweep.strategy,
                    rewind_cli_common::cli::CliStrategy::Starve
                );
            }
            _ => panic!("expected fork-sweep"),
        }
    }

    #[test]
    fn help_includes_intent_mechanism_and_examples_for_all_subcommands() {
        let mut root = RewindUnifiedCli::command();
        let top_help = root.render_long_help().to_string();
        assert!(
            top_help.contains("Intent & Outcome:")
                && top_help.contains("How It Works:")
                && top_help.contains("Examples:"),
            "top-level --help missing required sections:\n{top_help}"
        );
        for needle in [
            "starve",
            "--spurious-wakeups",
            "--stale-reads",
            "--timeout-chaos",
            "--interrupt-chaos",
        ] {
            assert!(
                top_help.contains(needle),
                "top-level --help missing {needle}:\n{top_help}"
            );
        }

        let expected_subcommands = [
            "diagnose",
            "check",
            "where",
            "events",
            "replay",
            "fork",
            "fork-sweep",
            "check-build",
            "bisect-order",
            "bisect-parallel",
            "minimize",
            "diff-runs",
            "diff-artifacts",
            "ls",
            "jvm",
            "py",
            "install-skills",
            "uninstall-plugin",
            "install-gradle",
        ];

        for name in expected_subcommands {
            let sub = root
                .find_subcommand_mut(name)
                .unwrap_or_else(|| panic!("missing subcommand {name}"));
            let help = sub.render_long_help().to_string();
            assert!(
                help.contains("Intent & Outcome:"),
                "`rewind {name} --help` missing `Intent & Outcome:`:\n{help}"
            );
            assert!(
                help.contains("How It Works:"),
                "`rewind {name} --help` missing `How It Works:`:\n{help}"
            );
            assert!(
                help.contains("Examples"),
                "`rewind {name} --help` missing `Examples`:\n{help}"
            );
            if matches!(name, "check" | "fork" | "fork-sweep") {
                for needle in [
                    "starve",
                    "--spurious-wakeups",
                    "--stale-reads",
                    "--timeout-chaos",
                    "--interrupt-chaos",
                ] {
                    assert!(
                        help.contains(needle),
                        "`rewind {name} --help` missing `{needle}`:\n{help}"
                    );
                }
            }
            if name == "check" {
                for needle in ["--strategy all", "--all-deterministic"] {
                    assert!(
                        help.contains(needle),
                        "`rewind check --help` missing `{needle}`:\n{help}"
                    );
                }
            }
        }
    }
}
