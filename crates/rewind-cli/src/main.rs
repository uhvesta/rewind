mod bisect_diff;
mod bisect_parallel;
mod build_cmds;
mod commands;
mod diff_minimize;
mod pointers;
mod prove_cmds;
mod repro_cmd;
mod search_cmds;
mod skills;
mod snapshot_cmd;
mod toolchain_cmd;
#[allow(dead_code)]
mod triage_cmd;
mod wave3_cmds;

use bisect_diff::{
    handle_bisect_order, handle_diff_artifacts, BisectOrderArgs, DiffArtifactsArgs,
};
use bisect_parallel::{handle_bisect_parallel, BisectParallelArgs};
use build_cmds::{
    handle_audit_build_syscalls, handle_audit_classpath, handle_bisect_change,
    handle_bisect_tasks, handle_build_diagnose, handle_verify_cache, handle_verify_inputs,
    AuditBuildSyscallsArgs, AuditClasspathArgs, BisectChangeArgs, BisectTasksArgs, DiagnoseArgs,
    VerifyCacheArgs, VerifyInputsArgs,
};
use clap::{Args, Command, CommandFactory, FromArgMatches, Parser, Subcommand};
use commands::{
    handle_check_build, handle_check_unified, handle_events_unified, handle_fork_sweep_unified,
    handle_fork_unified, handle_ls_unified, handle_replay_unified, handle_where, CheckBuildArgs,
    UnifiedCheckArgs, UnifiedForkArgs, UnifiedForkSweepArgs, UnifiedReplayArgs, WhereArgs,
    WhyNoReproArgs,
};
use diff_minimize::{handle_diff_runs, handle_minimize, DiffRunsArgs, MinimizeArgs};
use prove_cmds::{handle_prove, handle_prove_build, ProveArgs, ProveBuildArgs};
use repro_cmd::{handle_repro, ReproArgs};
use rewind_cli_common::cli::{AuditBytecodeArgs, EventsArgs, LsArgs, SliceCrashArgs};
use rewind_cli_common::commands::{handle_audit_bytecode, handle_slice_crash};
use search_cmds::{handle_bisect_time, handle_scan, BisectTimeArgs, ScanArgs};
use skills::{
    handle_install_gradle, handle_install_skills, InstallGradleArgs, InstallSkillsArgs,
};
use snapshot_cmd::{handle_snapshot_doctor, SnapshotDoctorArgs};
use toolchain_cmd::{handle_jdk_fetch, JdkFetchArgs};
use triage_cmd::TriageArgs;
use wave3_cmds::{
    handle_bazel_wrap, handle_classify_diff, handle_import_failure, handle_install_pytest,
    handle_unleash, handle_verify_config_cache, handle_verify_ic, BazelWrapArgs,
    ClassifyDiffArgs, ImportFailureArgs, InstallPytestArgs, UnleashArgs, VerifyConfigCacheArgs,
    VerifyIcArgs,
};

const TOP_LEVEL_HELP_TEMPLATE: &str = "\
{about-with-newline}
{usage-heading} {usage}

Commands:
{subcommands}
Options:
{options}{after-help}
";

const TOP_LEVEL_LONG_ABOUT: &str = "\
Deterministic concurrency, flakiness, and build-hermeticity debugger for JVM, Gradle, and Python.

Reproduces intermittent concurrency, timing, order, environment, and Gradle build-order
failures, localizes root causes, and constructs counterfactual causal proofs. Every
command emits `next:` pointers (and `\"next\"` arrays with `--json`).

Run `rewind <command> --help` as the single source of truth for flags, mechanics, and examples.";

const TOP_LEVEL_AFTER_HELP: &str = "\
Workflow Overview:
  check      Deterministic schedule/chaos/confirm/sleep/queue-delay/env checks
  hunt       Autonomous flake hunter, plus `hunt scan` & `hunt bytecode`
  repro      Reproduce capsules (`capsule-v1.json`/`capsule-v2.bin`) & `repro import`
  inspect    Inspect runs: `ls`, `where`, `events`, `diff`, `why-no-repro`, `slice`
  replay     Replay recorded runs & `fork`, `fork-sweep`, `minimize`
  prove      Counterfactual causal proof (`rewind-proof/v1` / `--verify`) & `prove build`
  bisect     Delta-debug & binary search: `order`, `parallel`, `tasks`, `time`, `change`
  build      Gradle checks: `check`, `diagnose`, `verify`, `classpath`, `syscalls`, `diff`
  triage     Root-cause failure classifier & `triage diff` (regression vs flake)
  setup      Toolchains & integrations: `gradle`, `pytest`, `skills`, `doctor`, `jdk`

Quick Start (see `rewind <command> --help` for flags, mechanics, and examples):
  rewind build diagnose --dir . --log build.log
  rewind triage -- tests/test_counter.py::test_counter_buggy
  rewind check --strategy all --seeds 50 -- tests/test_counter.py::test_counter_buggy";

#[derive(Debug, Parser)]
#[command(
    name = "rewind",
    version,
    about = "Deterministic concurrency, flakiness, and build-hermeticity debugger for JVM, Gradle, and Python",
    long_about = TOP_LEVEL_LONG_ABOUT,
    after_help = TOP_LEVEL_AFTER_HELP,
    help_template = TOP_LEVEL_HELP_TEMPLATE
)]
struct RewindUnifiedCli {
    #[command(subcommand)]
    command: RewindCommand,
}

#[derive(Clone, Debug, Args)]
#[command(args_conflicts_with_subcommands = true, subcommand_precedence_over_arg = true)]
struct HuntArgs {
    #[command(flatten)]
    unleash: UnleashArgs,

    #[command(subcommand)]
    command: Option<HuntSubcommand>,
}

#[derive(Clone, Debug, Subcommand)]
enum HuntSubcommand {
    /// Statically scan Java, Kotlin, and Python files for common flakiness smells.
    #[command(
        long_about = "\
Intent & Outcome:
  Perform a fast zero-execution static scan over Java, Kotlin, and Python files to
  rank flakiness smells with `next:` commands that exercise each one under Rewind.
  Kinds: `sleep`, `unseeded_random`, `hardcoded_port`, `absolute_path`,
  `fixed_temp_file`, `mutable_static_field`, `static_mutable_collection`,
  `shared_date_format`, `wall_clock`, `default_timezone`, `default_locale`,
  `reflection_order`. Each finding has a `severity` (high/medium/low) and a
  `scope` (test/main).

How It Works:
  Walks `--dir` deterministically across `.java`, `.kt`, `.kts`, and `.py` and applies
  curated line heuristics (Kotlin statics only at top level / `object` / `companion`).
  Clock, zone, locale, reflection, sleep and random smells in production code count
  only when a scanned test references that class (else `low`); low findings are left
  out of the text listing and `--limit` unless `--include-low` (JSON always has them).
  `next:` names only test classes that contain or reach a finding, with the matching
  flag: `--clock-epoch midnight`, `--tz-chaos`, `--locale-chaos`,
  `--collection-shuffle`, `--test-order-seed 1`, or `rewind check --sleep-sweep`.",
        after_help = "\
Examples:
  rewind hunt scan
  rewind hunt scan --dir src/test --limit 25
  rewind hunt scan --dir . --include-low --json

See Also:
  rewind hunt --help   Actively probe compiled JVM test classes
  rewind check --help  Run targeted concurrency/perturbation sweeps"
    )]
    Scan(ScanArgs),

    /// Statically audit JVM bytecode (`.class` files and JARs) for concurrency bugs and Gradle hazards.
    #[command(
        long_about = "\
Intent & Outcome:
  Scan compiled `.class` directories, multi-release JARs, or Gradle bytecode roots
  for concurrency hazards (unsynchronized shared writes, lock issues) and Gradle
  build hazards (`--gradle`), optionally caching `.rewind/class-summary-v1.bin`.

How It Works:
  Walks `--classpath` entries and/or auto-discovered `--project-dir` Gradle class
  roots (`--java-release` aware), inspects constant pools, field accesses, and
  invocations in pure Rust without running a JVM. A `--classpath` entry may be a
  directory, a single `.class` file, or a `.jar`/`.zip`; a missing or unsupported
  entry, a `--project-dir` with no compiled class roots, or zero analysed classes
  is an error (nothing analysed is never reported as clean).

Exit Codes:
  0  every class file was analysed and nothing was found
  1  findings (also used for errors)
  3  no findings, but the analysis is incomplete (`parseFailures` or `analysisNotes`)",
        after_help = "\
Examples:
  rewind hunt bytecode --project-dir . --gradle --json
  rewind hunt bytecode --classpath build/classes/java/main --write-summary .rewind/class-summary-v1.bin
  rewind hunt bytecode -c app.jar --java-release 21 --json

See Also:
  rewind inspect slice --help           Slice a crash trace to surgical BCI breakpoints
  rewind build verify config-cache --help Verify Gradle Configuration Cache compatibility"
    )]
    Bytecode(AuditBytecodeArgs),
}

#[derive(Clone, Debug, Args)]
#[command(args_conflicts_with_subcommands = true, subcommand_precedence_over_arg = true)]
struct ReproTopArgs {
    #[command(flatten)]
    repro: ReproArgs,

    #[command(subcommand)]
    command: Option<ReproSubcommand>,
}

#[derive(Clone, Debug, Subcommand)]
enum ReproSubcommand {
    /// Synthesize `capsule-v2.bin`, `ExpectedSignature`, and `FaultSpecV1` from CI logs or JUnit XML.
    #[command(
        long_about = "\
Intent & Outcome:
  Convert a raw CI console log, JVM/pytest traceback, or JUnit XML report into a
  binary `capsule-v2.bin` (`--out-capsule`), `ExpectedSignature` (`--out-signature`),
  and inferred `FaultSpecV1` (`--out-fault-spec`) with `next:` commands that run as printed.
  The capsule is a failure anchor only (no launch inputs): `rewind repro` rebuilds the
  launch locally for a JVM test and gives a diagnosis-only report otherwise.

How It Works:
  Detects log format (GitHub Actions, Jenkins, Gradle Enterprise, JUnit XML,
  pytest, or Java stack trace), extracts failing target, frames, worker prefix
  tests, and network/clock signals, and encodes deterministic `CapsuleV2` slabs.
  `--input` and `--log` are exclusive. Several JUnit failures: the outputs hold the
  first (a notice gives the count) unless `--select <N|TEST_ID>` picks another.",
        after_help = "\
Examples:
  rewind repro import --input build/test-results/test/TEST-AppTest.xml --out-capsule .rewind/capsule-v2.bin
  rewind repro import --log 'java.lang.AssertionError: boom' --out-signature sig.json --json
  rewind repro import --input TEST-suite.xml --select com.acme.FooTest#bar --out-capsule cap.bin

See Also:
  rewind repro --help        Reproduce a captured capsule locally
  rewind triage diff --help  Separate diff regressions from pre-existing flakes"
    )]
    Import(ImportFailureArgs),
}

#[derive(Clone, Debug, Args)]
struct InspectArgs {
    #[command(subcommand)]
    command: InspectSubcommand,
}

#[derive(Clone, Debug, Subcommand)]
enum InspectSubcommand {
    /// List recorded runs across `.rewind-rt/runs`, `.rewind/runs`, and `build/reports/rewind/runs`.
    #[command(
        long_about = "\
Intent & Outcome:
  List recorded runs with status, strategy, seed, step count, and target summary to
  locate failures (`fail`, `deadlock`, `timeout`, `unmanaged_error`, `divergence`)
  and their `run_id`s.

How It Works:
  Scans Rewind run stores (`.rewind-rt/runs`, `.rewind/runs`, and
  `build/reports/rewind/runs`, or `--store`), reads `run.json` metadata sorted
  newest-first, and filters by `--status`, `--target`, and `--limit`.",
        after_help = "\
Examples:
  rewind inspect ls
  rewind inspect ls --status fail --limit 20
  rewind inspect ls --target CounterTest --json

See Also:
  rewind inspect where --help   Inspect a listed `run_id` at its failure step
  rewind replay --help          Verify deterministic replay of a listed `run_id`"
    )]
    Ls(LsArgs),

    /// Reconstruct thread/lock/blocked/sleeping state at a step (defaults to failure step).
    #[command(
        long_about = "\
Intent & Outcome:
  Reconstruct exact per-thread execution state (`runnable`, `blocked`, `sleeping`,
  `finished`), held/waited resources, source locations, and surrounding events at
  `--step` (defaulting to the failure step), emitting `next:` pointers.

How It Works:
  Streams canonical `events.jsonl` from the resolved run store and folds thread
  and lock state transitions deterministically up to `--step` without
  re-executing the target.",
        after_help = "\
Examples:
  rewind inspect where a1b2c3d4
  rewind inspect where a1b2c3d4 --step 14 --context-window 8
  rewind inspect where a1b2c3d4 --step 14 --json

See Also:
  rewind inspect events --help  Query filtered execution events in a step window
  rewind replay fork --help     Branch a counterfactual schedule from <STEP> + 1
  rewind inspect diff --help    Diff two runs to pinpoint first divergence"
    )]
    Where(WhereArgs),

    /// Query canonical execution events recorded for a run.
    #[command(
        long_about = "\
Intent & Outcome:
  Query canonical execution events recorded for a run using bounded step-range,
  thread, and event-kind filters to build a focused timeline and `next:` pointers.

How It Works:
  Streams the run's recorded `events.jsonl` trace and filters records in-memory
  by `[--from, --to]`, `--thread`/`--tid`, and `--kind` without re-running the
  target.",
        after_help = "\
Examples:
  rewind inspect events a1b2c3d4 --from 10 --to 30
  rewind inspect events a1b2c3d4 --tid T1 --kind SYNC_BLOCK
  rewind inspect events a1b2c3d4 --kind MEM_WRITE --json

See Also:
  rewind inspect where --help  Reconstruct thread/lock state at a specific step
  rewind inspect diff --help   Compare events between passing and failing runs
  rewind inspect ls --help     List recorded runs and statuses"
    )]
    Events(EventsArgs),

    /// Diff two recorded runs side-by-side to pinpoint first canonical divergence.
    #[command(
        long_about = "\
Intent & Outcome:
  Compare two recorded runs side-by-side (passing vs. failing, or parent vs.
  diverged replay) to pinpoint the first canonical event divergence, lock/field/clock
  deltas, and `next:` pointers.

How It Works:
  Loads `events.jsonl` for both runs from the store, aligns canonical events
  step-by-step to locate the first divergence, and summarizes lock contention,
  memory access counts, and virtual-clock deltas.",
        after_help = "\
Examples:
  rewind inspect diff a1b2c3d4 e5f67890
  rewind inspect diff a1b2c3d4 e5f67890 --context 10 --json
  rewind inspect diff a1b2c3d4 e5f67890 --store .rewind/runs

See Also:
  rewind inspect where --help   Inspect full thread/lock state at the divergence step
  rewind inspect events --help  Filter raw canonical events around the divergence step
  rewind replay --help          Verify replay parity on a single run"
    )]
    Diff(DiffRunsArgs),

    /// Explain why a flaky bug did not reproduce across 7 control-plane diagnostics.
    #[command(
        long_about = "\
Intent & Outcome:
  Explain why a flaky bug failed to reproduce across 7 control-plane diagnostics
  (`target_executed`, `threads`, `callbacks`, `external_boundaries`, `clock`,
  `environment`, and `schedule_diversity`), emitting concrete `next:` commands.

How It Works:
  Inspects a stored run (`[RUN_ID]`) or batch (`--target`), verifying target
  execution, unmanaged boundary/callback/I/O/clock escapes, optional `--capsule`
  environment parity (OS/JDK/classpath/CPU), and distinct schedule coverage.",
        after_help = "\
Examples:
  rewind inspect why-no-repro
  rewind inspect why-no-repro a1b2c3d4 --capsule ci-capsule.json --json
  rewind inspect why-no-repro --target tests/test_app.py::test_fn

See Also:
  rewind triage --help  Classify root cause before spending seeds
  rewind check --help   Explore schedules with unmanaged/fault/delay options"
    )]
    WhyNoRepro(WhyNoReproArgs),

    /// Slice a JVM crash stack trace against compiled bytecode to produce surgical breakpoints.
    #[command(
        long_about = "\
Intent & Outcome:
  Map a JVM crash stack trace (`--stack-trace-file` or `--stack-trace`) onto
  compiled `.class` bytecode (`--classpath`) to emit a `TargetBciSet` JSON
  (`--output-bci-set`) for `rewind check --strategy surgical --target-bci-set`.

How It Works:
  Parses crash frames, resolves class/method/line bytecode offsets across
  `--classpath`, computes backward causal shared-read and mutator slices, and
  outputs surgical breakpoints and conflict sites with `next:` commands.",
        after_help = "\
Examples:
  rewind inspect slice --classpath build/classes/java/main --stack-trace-file crash.txt --output-bci-set target-bci.json --json
  rewind inspect slice -c build/classes/java/main --stack-trace 'java.lang.NullPointerException\\n\\tat com.example.App.run(App.java:42)'

See Also:
  rewind check --help          Run surgical schedule search with `--strategy surgical --target-bci-set`
  rewind hunt bytecode --help  Scan compiled bytecode for concurrency and Gradle hazards"
    )]
    Slice(SliceCrashArgs),
}

#[derive(Clone, Debug, Args)]
#[command(args_conflicts_with_subcommands = true, subcommand_precedence_over_arg = true)]
struct ReplayTopArgs {
    #[command(flatten)]
    replay: UnifiedReplayArgs,

    #[command(subcommand)]
    command: Option<ReplaySubcommand>,
}

#[derive(Clone, Debug, Subcommand)]
enum ReplaySubcommand {
    /// Replay through `<STEP>`, then explore a new schedule from `<STEP> + 1`.
    #[command(
        long_about = "\
Intent & Outcome:
  Replay a parent run deterministically through `<STEP>`, then branch onto a new
  schedule from `<STEP> + 1` to test counterfactual interleavings and produce a
  child `run_id` with `next:` pointers.

How It Works:
  Feeds the prefix `[0..STEP]` from `schedule.bin` into the cooperative scheduler
  (optionally accelerated via `--snapshot-mode`), then switches to `--seed` and
  `--strategy` at `<STEP> + 1` while preserving virtual clock, RNG, and chaos
  continuity.",
        after_help = "\
Examples:
  rewind replay fork a1b2c3d4 14 --seed 1
  rewind replay fork a1b2c3d4 --from 14 --seed 2 --strategy pct-sync
  rewind replay fork a1b2c3d4 14 --seed 0 --json

See Also:
  rewind replay fork-sweep --help  Sweep fork steps across `[--from, --to]`
  rewind prove --help              Automate counterfactual proof and source-range ranking
  rewind inspect where --help      Choose a `<STEP>` from thread/lock state"
    )]
    Fork(UnifiedForkArgs),

    /// Sweep fork steps across `[from, to]` to surface suffix failures.
    #[command(
        long_about = "\
Intent & Outcome:
  Sweep counterfactual fork points across `[--from, --to]` to surface nearby suffix
  failures or map the passing/failing boundary, emitting failing fork `run_id`s
  and `next:` pointers.

How It Works:
  Iterates steps from `--from` to `--to` by `--stride` (optionally in parallel via
  `--jobs` and accelerated via `--snapshot-mode`), replaying each prefix and
  exploring `--seeds` suffix schedules per step.",
        after_help = "\
Examples:
  rewind replay fork-sweep a1b2c3d4 --from 10 --to 30
  rewind replay fork-sweep a1b2c3d4 --from 10 --to 30 --stride 2 --seeds 3 --strategy pct-sync --keep-going
  rewind replay fork-sweep a1b2c3d4 --from 0 --to 50 --jobs 2 --json

See Also:
  rewind replay fork --help      Single-step counterfactual fork from `<STEP> + 1`
  rewind replay minimize --help  Shrink a failing schedule to minimal context switches
  rewind inspect where --help    Inspect thread/lock state around `<STEP>`"
    )]
    ForkSweep(UnifiedForkSweepArgs),

    /// Delta-debug a failing schedule into a minimal set of context switches.
    #[command(
        long_about = "\
Intent & Outcome:
  Shrink a failing multi-threaded schedule into a minimal set of context switches
  that still triggers the failure, emitting `minimized_run_id`,
  `minimal_switch_points`, and `next:` pointers.

How It Works:
  Groups consecutive same-thread steps from `schedule.bin` into blocks and runs
  `ddmin` / greedy switch-block elimination within `--max-runs` until every
  remaining context switch is required.",
        after_help = "\
Examples:
  rewind replay minimize a1b2c3d4
  rewind replay minimize a1b2c3d4 --max-runs 100 --json
  rewind replay minimize a1b2c3d4 --runtime jvm --cp build/classes/java/test

See Also:
  rewind prove --help         Prove & rank the minimal causal `decidingRange`
  rewind inspect where --help Inspect state at each minimal switch point
  rewind inspect diff --help  Compare minimized run against a passing sibling"
    )]
    Minimize(MinimizeArgs),
}

#[derive(Clone, Debug, Args)]
#[command(args_conflicts_with_subcommands = true, subcommand_precedence_over_arg = true)]
struct ProveTopArgs {
    #[command(flatten)]
    prove: ProveArgs,

    #[command(subcommand)]
    command: Option<ProveSubcommand>,
}

#[derive(Clone, Debug, Subcommand)]
enum ProveSubcommand {
    /// Prove the minimal adjacent Gradle task swap causing a build failure or output diff.
    #[command(
        long_about = "\
Intent & Outcome:
  Isolate and verify a single adjacent Gradle task swap `(TaskA, TaskB)`
  necessary and sufficient to flip pass/fail or `--output-file` SHA-256 digests,
  emitting `PROVEN_BUILD_CAUSAL`, `mustRunAfter` fixes, and `proof.json`.

How It Works:
  Accepts `--passing-order` and `--failing-order` (or discovers them across
  `--seeds`), bisects permutations against `./gradlew` (optionally via `--vm` or
  `--snapshot-mode`) to an adjacent swap, and saves a `rewind-proof/v1` file.",
        after_help = "\
Examples:
  rewind prove build --dir . --passing-order :a,:b,:c --failing-order :c,:b,:a --json
  rewind prove build --dir examples/jvm-gradle-project --seeds 10 -- :sub-a:gen :sub-b:use
  rewind prove build --dir . --output-file build/libs/app.jar --out proof.json -- assemble

See Also:
  rewind build check --help   Shuffle task graphs and detect conflicting task pairs
  rewind bisect tasks --help  Delta-debug conflicting pairs without proof generation
  rewind prove --help         Re-verify any `proof.json` with `--verify`"
    )]
    Build(ProveBuildArgs),
}

#[derive(Clone, Debug, Args)]
struct BisectArgs {
    #[command(subcommand)]
    command: BisectSubcommand,
}

#[derive(Clone, Debug, Subcommand)]
enum BisectSubcommand {
    /// Delta-debug test-order pollution into a minimal `(polluter, victim)` pair.
    #[command(
        long_about = "\
Intent & Outcome:
  Delta-debug test-order pollution across an ordered test sequence into a minimal
  `(polluter, victim)` pair (or minimal failing prefix), retaining the failing
  `run_id` and `next:` pointers.

How It Works:
  Binary-searches the earliest failing prefix (or skips straight to `--victim`)
  and applies `ddmin` subset reduction while preserving execution order, pruning
  ephemeral passing runs.",
        after_help = "\
Examples:
  rewind bisect order -- test_a test_b test_c
  rewind bisect order --test-order-seed 42 --max-runs 50 -- tests/test_suite.py::test_1 tests/test_suite.py::test_2
  rewind bisect order --runtime jvm --junit --victim com.example.T#victim -- com.example.T#p1 com.example.T#victim

See Also:
  rewind triage --help           Confirm `order_dependency` before bisecting
  rewind check --help            Reproduce under shuffled test ordering (`--test-order-seed`)
  rewind bisect parallel --help  Delta-debug parallel test collisions"
    )]
    Order(BisectOrderArgs),

    /// Delta-debug parallel test collisions into a minimal colliding pair.
    #[command(
        long_about = "\
Intent & Outcome:
  Delta-debug parallel test collisions (shared files, ports, globals, or static
  state) into a minimal colliding pair or subset, retaining failing `run_id`s
  and `next:` pointers.

How It Works:
  Evaluates candidate test subsets concurrently across `--jobs` workers under
  Rewind scheduling and applies `ddmin` reduction until no smaller subset
  reproduces the parallel collision.",
        after_help = "\
Examples:
  rewind bisect parallel --jobs 2 -- test_a test_b test_c
  rewind bisect parallel --jobs 2 --max-runs 80 -- tests/test_a.py::test_1 tests/test_b.py::test_2
  rewind bisect parallel --runtime jvm --junit --jobs 2 -- com.example.A#t1 com.example.B#t2

See Also:
  rewind bisect order --help  Delta-debug sequential test-order pollution
  rewind check --help         Isolate port/race issues with `--port-isolation` or `--detect-port-leaks`"
    )]
    Parallel(BisectParallelArgs),

    /// Delta-debug failing vs passing Gradle task execution orders into a minimal conflicting pair.
    #[command(
        long_about = "\
Intent & Outcome:
  Isolate the minimal conflicting Gradle task pair `(earlier_in_pass, later_in_pass)`
  behind an order-dependent build failure or nondeterministic `--output-file` hash.

How It Works:
  Takes `--passing-order` and `--failing-order` (or discovers them via seeds) and
  runs binary/`ddmin` permutation search via `./gradlew` up to `--max-runs`
  (optionally accelerated with `--snapshot-mode`) to pinpoint the flipping swap.",
        after_help = "\
Examples:
  rewind bisect tasks --dir . --passing-order :a,:b,:c --failing-order :c,:b,:a
  rewind bisect tasks --dir . --seeds 10 --output-file build/libs/app.jar -- :a:gen :b:use
  rewind bisect tasks --dir . --json

See Also:
  rewind build check --help  Discover conflicting task orders across shuffled seeds
  rewind prove build --help  Prove the minimal swap and emit `mustRunAfter` fixes"
    )]
    Tasks(BisectTasksArgs),

    /// Binary-search virtual-clock timestamps `[from-epoch, to-epoch]` or `--queue-delay` thresholds.
    #[command(
        long_about = "\
Intent & Outcome:
  Pinpoint exact UTC timestamps where date/clock-dependent tests flip (expiry,
  DST, leap day, Y2038), or pass `--queue-delay` to binary-search async dispatch
  delays, emitting `last_pass`, `first_fail`, and `next:` pointers.

How It Works:
  Evaluates controlled virtual epochs across `[--from-epoch, --to-epoch]` (plus
  optional `--probe-presets` like `midnight`, `leap_day`, `y2038`, `dst`) and
  binary-searches down to `--tolerance-ms`, or delegates to queue-delay search
  when `--queue-delay` is passed.",
        after_help = "\
Examples:
  rewind bisect time --from-epoch 2024-01-01 --to-epoch 2030-01-01 -- tests/test_cert.py::test_expiry
  rewind bisect time --probe-presets --json -- com.example.ClockTest#testMidnight
  rewind bisect time --queue-delay --queue-delay-max-ms 2000 -- com.example.AsyncTest#race

See Also:
  rewind check --help  Use `--sweep-queue-delay`, `--sleep-sweep`, or `--sweep-env`"
    )]
    Time(BisectTimeArgs),

    /// Binary-search git commit history `[good..bad]` using clean `git archive` snapshots.
    #[command(
        long_about = "\
Intent & Outcome:
  Find the exact first bad git commit that introduced a build or test regression
  without mutating your working tree, reporting `first_bad_commit`,
  `last_good_commit`, changed files, and `next:` pointers.

How It Works:
  Resolves the first-parent commit range `[--good..--bad]` and binary-searches
  commits by extracting each revision via `git archive` into a fresh temp dir and
  running `<COMMAND>`.",
        after_help = "\
Examples:
  rewind bisect change --good v1.0.0 --bad HEAD -- ./gradlew test
  rewind bisect change --dir . --good HEAD~10 --json -- sh -c 'cargo test'
  rewind bisect change --good abc1234 -- ./check.sh

See Also:
  rewind triage diff --help  Classify failures against a diff
  rewind prove --help        Prove causality on the failing commit"
    )]
    Change(BisectChangeArgs),
}

#[derive(Clone, Debug, Args)]
struct BuildArgs {
    #[command(subcommand)]
    command: BuildSubcommand,
}

#[derive(Clone, Debug, Subcommand)]
enum BuildSubcommand {
    /// Run Gradle task-order shuffling and pinpoint conflicting task pairs.
    #[command(
        long_about = "\
Intent & Outcome:
  Detect order-dependent Gradle task failures and nondeterministic build outputs
  across shuffled task graphs, reporting `conflicting_task_pairs`, `output_variants`,
  and `next:` pointers.

How It Works:
  Executes `./gradlew` across `--seeds` cycle-free `mustRunAfter` permutations
  (preserving `dependsOn` edges with `--rerun-tasks --no-build-cache`, optionally
  isolated via `--vm-offline`) and SHA-256-hashes `--output-file` targets to
  correlate conflicts with earlier/later task pairs.",
        after_help = "\
Examples:
  rewind build check --dir examples/jvm-gradle-project --seeds 10 -- :sub-a:gen :sub-b:use
  rewind build check --seeds 10 --output-file build/libs/app.jar --stop-on-conflict -- assemble
  rewind build check --dir . --seeds 10 --json -- check

See Also:
  rewind bisect tasks --help  Delta-debug conflicting pairs to minimal edge set
  rewind prove build --help   Synthesize & verify a minimal `mustRunAfter` fix
  rewind build diff --help    Explain byte-level differences between build outputs"
    )]
    Check(CheckBuildArgs),

    /// Triage failed Gradle builds, console logs, task causal chains, and bytecode lint.
    #[command(
        long_about = "\
Intent & Outcome:
  Explain why a Gradle build failed by combining failure-report/XML/log triage
  (`[infra]` vs `[code]`) with upstream causal task chains, missing-producer
  hints, and Kotlin/Groovy remediations (`--bytecode-lint` optional).

How It Works:
  Reads `build/reports/rewind/` reports, `**/build/test-results/**/TEST-*.xml`,
  cache fingerprints, hermeticity reports, task I/O manifests, and optional `--log`
  without re-running Gradle tasks, emitting deduplicated `next:` commands.",
        after_help = "\
Examples:
  rewind build diagnose
  rewind build diagnose --dir examples/jvm-gradle-project --log build.log
  rewind build diagnose --dir . --bytecode-lint --json

See Also:
  rewind repro --help        Reproduce & localize from a captured capsule
  rewind build check --help  Shuffle Gradle tasks for order or cache flakiness
  rewind build verify --help Verify cache relocatability, inputs, config-cache, & IC"
    )]
    Diagnose(DiagnoseArgs),

    /// Verify Gradle build cache relocatability, declared task inputs, configuration cache, or incremental compilation.
    #[command(
        long_about = "\
Intent & Outcome:
  Verify Gradle build determinism and hermeticity across four specialized checks:
  `cache`, `inputs`, `config-cache`, and `ic` (incremental compilation parity).

How It Works:
  Dispatches to the chosen verifier (`rewind build verify <subcommand> --help` for
  flags, verdicts, and exit codes).",
        after_help = "\
Examples:
  rewind build verify cache --dir . -- assemble
  rewind build verify inputs --dir . -- :compileJava
  rewind build verify config-cache --dir . -- build
  rewind build verify ic --dir .

See Also:
  rewind build diagnose --help  Diagnose failures and task chains
  rewind build check --help     Shuffle task execution order"
    )]
    Verify(BuildVerifyArgs),

    /// Audit JVM classpath jars/directories for duplicate classes and ABI linkage errors.
    #[command(
        long_about = "\
Intent & Outcome:
  Diagnose `NoSuchMethodError`, `NoSuchFieldError`, `ClassNotFoundException`,
  `NoClassDefFoundError`, and shadowed classes/resources across a JVM classpath,
  pinpointing winning vs. shadowed JARs.

How It Works:
  Reads `--cp`, or for `--dir` uses the resolved Gradle test runtime classpath
  cached by an earlier `rewind check` (falling back to build output directory
  discovery). Parses `.class` constant pools in order and resolves `--symbol` /
  `--error` queries.

Exit Codes:
  0  clean: no member-level conflict, every query resolved
  1  conflict: duplicate class with different members, or query proving absence/mismatch
  2  incomplete or unusable (missing/unreadable entries without `--allow-missing`)",
        after_help = "\
Examples:
  rewind build classpath --cp lib/a.jar:lib/b.jar --error 'NoSuchMethodError: com.example.Helper.run'
  rewind build classpath --dir . --symbol 'com.example.Helper#run' --json
  rewind build classpath --cp \"$CP\" --allow-missing

See Also:
  rewind build diagnose --help  Surface classpath linkage failures from Gradle logs
  rewind check --help           Shuffle duplicate classpath entries (`--shuffle-classpath`)"
    )]
    Classpath(AuditClasspathArgs),

    /// Audit Gradle build filesystem syscalls against declared task inputs and outputs.
    #[command(
        long_about = "\
Intent & Outcome:
  Detect undeclared file reads (`openat` read-only) and writes (`openat` write,
  `rename`, `unlink`) during a Gradle build that break incrementality or caching,
  returning exit code 1 with `@InputFile`/`@OutputFile` fixes and `next:` pointers.

How It Works:
  Compares declared inputs/outputs from `cache-fingerprints.json` or
  `task-io-manifest.json` (`--fingerprints`) against an offline `--syscall-log` or
  live `strace` execution natively on Linux or inside a `--vm` Linux instance.",
        after_help = "\
Examples:
  rewind build syscalls --dir . --syscall-log strace.log --json
  rewind build syscalls --dir . --vm --criu-vm rewind-linux -- :compileJava
  rewind build syscalls --dir . --fingerprints build/reports/rewind/cache-fingerprints.json -- build

See Also:
  rewind build verify inputs --help  Verify declared task inputs in an isolated sandbox
  rewind build diff --help           Compare two generated artifacts byte-for-byte"
    )]
    Syscalls(AuditBuildSyscallsArgs),

    /// Compare two build artifacts (ZIP/JAR/WHL archives, files, or directories) deterministically.
    #[command(
        long_about = "\
Intent & Outcome:
  Compare two build artifacts (ZIP/JAR/WHL archives, regular files, or directories)
  to classify non-reproducible diffs (`entry_order`, `timestamp`, `permissions`,
  `embedded_absolute_path`, `embedded_hostname_or_user`, `reordered_lines`,
  `lambda_numbering`, `content_diff`), attribute writers via `--writers`, and emit
  remediations. `kind: identical` (exit 0) only when bytes match.

How It Works:
  Parses ZIP/JAR/WHL central directories and inflates entries in pure Rust (or
  walks files/directories), comparing order, timestamps, permissions, digests, and
  content patterns up to `--max-entries`, optionally joining `--writers` manifests.",
        after_help = "\
Examples:
  rewind build diff build/libs/a.jar build/libs/b.jar
  rewind build diff dist/a.jar dist/b.jar --writers build/reports/rewind/task-io-manifest.json
  rewind build diff dist/run1 dist/run2 --max-entries 100 --json

See Also:
  rewind build check --help         Generate artifacts across shuffled task orders
  rewind build verify cache --help  Verify cache relocatability across directories"
    )]
    Diff(DiffArtifactsArgs),
}

#[derive(Clone, Debug, Args)]
struct BuildVerifyArgs {
    #[command(subcommand)]
    command: BuildVerifySubcommand,
}

#[derive(Clone, Debug, Subcommand)]
enum BuildVerifySubcommand {
    /// Verify Gradle build cache relocatability across two distinct workspace directories.
    #[command(
        long_about = "\
Intent & Outcome:
  Prove whether Gradle task outputs are relocatable across workspace paths
  (`relocatable=true`) or polluted by embedded paths or nondeterministic bytes,
  emitting `next:` pointers.

How It Works:
  Populates a local build cache from workspace A, builds `--build-cache` in a
  differently named workspace B, verifies `FROM-CACHE` hits, and byte-diffs
  the cached outputs against a clean build.

Verdict & Exit Codes (`verdict` in JSON; `relocatable` is true only for 0):
  0  relocatable       FROM-CACHE hit(s) in B and every compared output matched
  1  not_relocatable   B missed entries A stored, missing output, or embedded workspace path
  1  not_reproducible  cache keys relocated, but outputs differ in content
  2  inconclusive      no FROM-CACHE hit and nothing stored, or no outputs compared",
        after_help = "\
Examples:
  rewind build verify cache --dir . -- assemble
  rewind build verify cache --dir . --output-path build/libs/app.jar --json -- build

See Also:
  rewind build diff --help           Compare two artifact outputs in detail
  rewind build verify config-cache --help Check Configuration Cache compatibility"
    )]
    Cache(VerifyCacheArgs),

    /// Verify a Gradle task's declared inputs in an isolated allowlist sandbox.
    #[command(
        long_about = "\
Intent & Outcome:
  Catch undeclared Gradle task inputs (hidden files read from the project tree) by
  running the task inside an isolated allowlist sandbox, returning missing paths
  and `@InputFile` suggestions.

How It Works:
  Reads declared inputs from `cache-fingerprints.json` or `task-io-manifest.json`
  (or `--fingerprints`), constructs an isolated sandbox via `--sandbox`, runs
  `<TASK>`, and maps missing-file failures back to project inputs.",
        after_help = "\
Examples:
  rewind build verify inputs --dir . -- :compileJava
  rewind build verify inputs --dir . --sandbox symlink --allow gradle.properties -- :processResources
  rewind build verify inputs --dir . --json -- :genDocs

See Also:
  rewind build syscalls --help  Trace actual `openat`/`rename` syscalls vs declarations
  rewind build diagnose --help  Inspect build failure causal chains"
    )]
    Inputs(VerifyInputsArgs),

    /// Prove Gradle Configuration Cache compatibility across cold and warm `./gradlew` runs.
    #[command(
        long_about = "\
Intent & Outcome:
  Verify that Gradle tasks store and reuse the Configuration Cache cleanly across
  cold and warm `./gradlew` invocations, returning actionable Kotlin/Groovy
  remediations and exit code 1 on incompatibility or cache invalidation.

How It Works:
  Clears `.gradle/configuration-cache` (unless `--no-clear-cache`), runs a cold
  `--configuration-cache` build followed by a warm build with `--configuration-cache-problems`
  (`--problems`), and parses stdout plus HTML/JSON configuration-cache reports.",
        after_help = "\
Examples:
  rewind build verify config-cache --dir . -- build
  rewind build verify config-cache --dir . --problems warn --json -- check

See Also:
  rewind build verify cache --help  Test Gradle build-cache relocatability
  rewind hunt bytecode --help       Audit compiled Gradle task bytecode for hazards"
    )]
    ConfigCache(VerifyConfigCacheArgs),

    /// Verify Gradle incremental compilation parity against a clean `--rerun-tasks` build.
    #[command(
        long_about = "\
Intent & Outcome:
  Detect incremental-compilation drift where an incremental Gradle build produces
  different `.class` ABI signatures, annotations, or bytecode than a clean
  `--rerun-tasks --no-build-cache` build. `verdict` is `match` (exit 0),
  `diverged` (exit 1), or `inconclusive` (exit 2).

How It Works:
  Executes an incremental `./gradlew` compile (`classes testClasses` by default),
  snapshots compiled `.class` ABI fingerprints, runs a clean `--rerun-tasks`
  build, and compares every class while filtering harmless constant-pool reordering.",
        after_help = "\
Examples:
  rewind build verify ic --dir .
  rewind build verify ic --dir . --max-findings 64 --json -- classes testClasses

See Also:
  rewind build verify cache --help         Verify build-cache relocatability
  rewind build verify config-cache --help  Verify Gradle Configuration Cache reuse"
    )]
    Ic(VerifyIcArgs),
}

#[derive(Clone, Debug, Args)]
#[command(args_conflicts_with_subcommands = true, subcommand_precedence_over_arg = true)]
struct TriageTopArgs {
    #[command(flatten)]
    triage: TriageArgs,

    #[command(subcommand)]
    command: Option<TriageSubcommand>,
}

#[derive(Clone, Debug, Subcommand)]
enum TriageSubcommand {
    /// Classify test failures against a unified diff as `likely_regression`, `pre_existing_flake`, or `needs_verification`.
    #[command(
        long_about = "\
Intent & Outcome:
  Separate newly introduced diff regressions (`likely_regression`) from untouched
  pre-existing flakes (`pre_existing_flake`) or ambiguous failures
  (`needs_verification`), emitting confidence scores and `next:` commands.

How It Works:
  Parses unified diffs (`--diff`, `--diff-text`, or `--git-range`), maps changed
  paths/lines/symbols against `--coverage` profiles and `--stack-frame` traces,
  and incorporates optional `--flake-axis` evidence.",
        after_help = "\
Examples:
  rewind triage diff --git-range HEAD~1..HEAD --test-id com.acme.OrderTest#testPay --stack-frame 'com.acme.OrderService.pay(OrderService.java:42)'
  rewind triage diff --diff pr.patch --coverage coverage.json --json

See Also:
  rewind triage --help        Classify an individual failing test or run ID
  rewind repro import --help  Import CI failures before diff classification"
    )]
    Diff(ClassifyDiffArgs),
}

#[derive(Clone, Debug, Args)]
struct SetupArgs {
    #[command(subcommand)]
    command: SetupSubcommand,
}

#[derive(Clone, Debug, Subcommand)]
enum SetupSubcommand {
    /// Extract embedded Gradle plugin JARs and init scripts into `~/.rewind` (or `--dir`).
    #[command(
        long_about = "\
Intent & Outcome:
  Extract Rewind's embedded Gradle plugin JARs and init scripts into `~/.rewind`
  (or `--dir`) and optionally enable or remove the always-on failure-capsule
  profiler under `<GRADLE_USER_HOME>/init.d/`.

How It Works:
  Exactly one operation per invocation (`--always-on`, `--uninstall` and `--status`
  are mutually exclusive). `--json` works with every operation and includes `next`
  pointers.",
        after_help = "\
Examples:
  rewind setup gradle
  rewind setup gradle --always-on --profile-tier tier1
  rewind setup gradle --status --json
  rewind setup gradle --uninstall

See Also:
  rewind repro --help           Reproduce and localize failures from captured capsules
  rewind build diagnose --help  Passive analysis of `failure-report.json` / logs
  rewind build check --help     Shuffle Gradle task graphs for ordering/cache bugs"
    )]
    Gradle(InstallGradleArgs),

    /// Install, inspect, or remove always-on failure-only pytest hook in `conftest.py`.
    #[command(
        long_about = "\
Intent & Outcome:
  Idempotently install a zero-overhead failure-only pytest hook in `conftest.py`
  and `.rewind/pytest_always_on.json`, inspect `--status`, or cleanly `--uninstall`
  Rewind's managed block while preserving existing user fixtures.

How It Works:
  Manages `# rewind:always-on:begin` / `# rewind:always-on:end` markers in
  `conftest.py` gated by `REWIND_PROFILE != off` so passing tests perform zero
  disk writes and failures record `.rewind/pytest-last-failure.json`.",
        after_help = "\
Examples:
  rewind setup pytest --dir . --always-on
  rewind setup pytest --dir . --status --json
  rewind setup pytest --dir . --uninstall

See Also:
  rewind setup gradle --help  Configure always-on Gradle profiling
  rewind check --help         Run deterministic Python concurrency checks"
    )]
    Pytest(InstallPytestArgs),

    /// Human-only interactive installer/uninstaller (`--uninstall`) for agent plugin & skill bundles.
    #[command(
        long_about = "\
Intent & Outcome:
  Interactively install (or `--uninstall`) Rewind skills and optional Gradle
  plugin bundles into human agent hosts (Antigravity, Copilot CLI, Claude Code).

How It Works:
  Verifies an interactive human TTY (refusing non-TTY or agent environments) and
  writes or removes embedded skill files, agent/rule configs, and optionally
  `~/.rewind/` Gradle JARs for `--target`.",
        after_help = "\
Examples (must be run interactively in a human terminal):
  rewind setup skills
  rewind setup skills --target claude --without-gradle
  rewind setup skills --uninstall --target copilot

See Also:
  rewind setup gradle --help  Extract Gradle JARs and configure `--always-on` without skills"
    )]
    Skills(InstallSkillsArgs),

    /// Probe host CoW filesystem, CRIU, open-source VM runtimes, and cached Linux JDKs.
    #[command(
        long_about = "\
Intent & Outcome:
  Report which snapshot tools the host has. Only `turbo` (in-process prefix
  replay; no process image) is implemented: `criu` and `vm` are listed with the
  detected tools and marked not implemented (they are refused). Also reports
  APFS/reflink CoW and the Lima VM + cached Linux JDK used by
  `build check --vm-offline`, with `next:` pointers.

How It Works:
  Probes host OS/arch, filesystem reflink/clone support, `criu`, `limactl`, Apple
  `container`, `vfkit`, `firecracker`, and `colima`, plus `REWIND_TOOLCHAINS_DIR`.",
        after_help = "\
Examples:
  rewind setup doctor
  rewind setup doctor --criu-vm rewind-criu --json

See Also:
  rewind setup jdk --help     Download/cache hermetic OpenJDKs (`linux`/`darwin`)
  rewind replay fork --help   Use `--snapshot-mode turbo` for deep-prefix forks
  rewind build check --help   Use `--vm-offline` for Gradle task builds"
    )]
    Doctor(SnapshotDoctorArgs),

    /// Fetch or list cached hermetic GPLv2+CE OpenJDK toolchains (`temurin`, `zulu`, `zulu-crac`, `microsoft`, `corretto`, `openjdk`).
    #[command(
        long_about = "\
Intent & Outcome:
  Download, SHA-256 verify, and cache hermetic GPLv2+CE OpenJDK toolchains
  (`8`, `11`, `17`, `19`, `21`, `25` across macOS/Linux, arm64/x64) — or `--list`
  cached toolchains and compatibility matrix — for offline `--jdk-vendor`/`--jdk-version`.

How It Works:
  With `--list`, scans `REWIND_TOOLCHAINS_DIR` (`~/.rewind/toolchains`) and prints
  the cache and support matrix. Otherwise validates `--vendor`/`--version`,
  fetches and SHA-256-verifies the archive, writes its manifest, and emits `next:` pointers.",
        after_help = "\
Examples:
  rewind setup jdk --list --json
  rewind setup jdk --vendor temurin --version 21
  rewind setup jdk --vendor zulu-crac --version 21 --os linux --arch arm64 --json

See Also:
  rewind setup doctor --help  Verify snapshot/VM readiness alongside cached Linux JDKs
  rewind check --help         Run tests under `--jdk-vendor` and `--jdk-version`"
    )]
    Jdk(JdkFetchArgs),
}

#[derive(Debug, Subcommand)]
enum RewindCommand {
    /// Run deterministic concurrency, perturbation, or targeted sweep checks (`--confirm`, `--sleep-sweep`, `--sweep-queue-delay`, `--sweep-env`).
    #[command(
        long_about = "\
Intent & Outcome:
  Search deterministic thread schedules to reproduce intermittent concurrency,
  timing, classpath, or boundary bugs (or run `--confirm`, `--sleep-sweep`,
  `--sweep-queue-delay`, `--sweep-env`), clustering failures (`clustering`) and
  reporting failing `run_id`s, `decidingStep` (or `decidingRange`), and `next:`
  pointers.

How It Works:
  Runs threads under Rewind's single-token cooperative scheduler (`--strategy`)
  across `--seeds` with optional zero-false-positive detectors, chaos perturbations,
  virtual clocks, and boundary/snapshot controls (`--unmanaged`, `--port-isolation`,
  `--fault-spec`, `--queue-delay-max-ms`, `--snapshot-mode`). Automatically
  clusters failures and correlates ordering predicates, or runs targeted confirmation
  / sweep modes (`--confirm <RUN_ID>`, `--sleep-sweep`, `--sweep-queue-delay`,
  `--sweep-env`).",
        after_help = "\
Examples:
  rewind check --strategy all --seeds 50 -- tests/test_counter.py::test_counter_buggy
  rewind check --strategy exhaustive --max-preemptions 2 -- tests/test_counter.py::test_counter_buggy
  rewind check --strategy guided --seeds 40 -- tests/test_counter.py::test_counter_buggy
  rewind check --confirm a1b2c3d4 --attempts 20
  rewind check --sleep-sweep -- tests/test_timing.py::test_wait
  rewind check --sweep-queue-delay --queue-delay-max-ms 2000 -- com.example.AsyncTest#race
  rewind check --sweep-env --all-factors -- tests/test_env.py::test_tz

See Also:
  rewind inspect where --help  Inspect thread/lock state at decidingStep
  rewind prove --help          Counterfactual proof & culprit source-range ranking
  rewind inspect why-no-repro --help Diagnose runs that pass or miss managed boundaries"
    )]
    Check(UnifiedCheckArgs),

    /// Hunt compiled JVM tests for flaky tests (`rewind hunt`), or run `scan` / `bytecode` static analysis.
    #[command(
        long_about = "\
Intent & Outcome:
  Find tests that WILL flake without being told which ones: probe every compiled JVM
  test class under deterministic perturbations, admit only failures that replay to
  the same eventHash and have a passing twin, and print a category, a fix hint and a
  `rewind check` repro command for each (or run `rewind hunt scan` / `rewind hunt bytecode`).

How It Works:
  Finds compiled test classes (`--test-classes`, else Gradle/Maven test classes),
  builds risk profiles from bytecode, runs an unperturbed baseline per class, then
  uses a Thompson bandit across `nondex_shuffle`, `tuscan_order`,
  `clock_deadline_margin`, `pos_schedule`, `syncp_race_witness`, and
  `stale_reads_weak_cas`, gating admitted failures via replay and passing twins.
  Exit codes: 0 = no flake admitted; 1 = flake admitted; 2 = inconclusive.",
        after_help = "\
Examples:
  rewind hunt --dir . --jobs 2 --out build/reports/rewind/hunt.json
  rewind hunt --dir . --plan-only --include 'com.acme.*'
  rewind hunt scan --dir . --limit 25
  rewind hunt bytecode --project-dir . --gradle --json

See Also:
  rewind check --help         Re-run an admitted flake with `--seeds 200`
  rewind bisect order --help  Find the polluter of an order-dependent victim"
    )]
    Hunt(HuntArgs),

    /// Reproduce failures from `capsule-v1.json` / `capsule-v2.bin` / Bazel, or `repro import` from CI logs.
    #[command(
        long_about = "\
Intent & Outcome:
  Reproduce a failed Gradle build or test from a captured `capsule-v1.json`
  (`rewind-capsule/v1`), Bazel capsule, or imported `capsule-v2.bin`, separating
  `[PROVEN]` from `[candidate]` culprit source ranges (`rewind-proof/v1`) with
  `next:` pointers (or synthesize anchors via `rewind repro import`).

How It Works:
  Loads `<CAPSULE_PATH>` (or discovers the newest capsule under `--dir` with `--last`),
  verifies OS/JDK/CPU/classpath parity, enforces capsule trust policy, reruns uninstrumented,
  probes order sensitivity, runs `SyncSketchV1`-guided schedule search up to `--seeds`,
  and drives counterfactual causal proof.

Exit Codes:
  1  Failure or flake reproduced/classified (`deterministic_failure`, `flake_proven`, `flake_suspected`, `infrastructure`).
  2  Inconclusive, diagnosis-only, or launch blocked by capsule trust policy (`trust.blocked`).",
        after_help = "\
Examples:
  rewind repro --last
  rewind repro build/reports/rewind/capsule-v1.json --seeds 200 --json
  rewind repro capsule-v2.bin --dir . --target com.acme.FooTest#bar --seeds 50
  rewind repro import --input build/test-results/test/TEST-AppTest.xml --out-capsule .rewind/capsule-v2.bin

See Also:
  rewind build diagnose --help        Passive analysis of Gradle reports/logs
  rewind prove --help                 Counterfactual causal proof of a failing run
  rewind inspect why-no-repro --help  Explain why a flaky bug did not reproduce locally"
    )]
    Repro(ReproTopArgs),

    /// Inspect recorded runs, state snapshots, events, diffs, no-repro diagnostics, and crash slices.
    #[command(
        long_about = "\
Intent & Outcome:
  Inspect recorded runs and bytecode slices without re-running tests: `ls`, `where`,
  `events`, `diff`, `why-no-repro`, and `slice`.

How It Works:
  Reads `.rewind-rt/runs`, `.rewind/runs`, or `build/reports/rewind/runs` traces
  and compiled classes (`slice`) — run `rewind inspect <subcommand> --help` for flags.",
        after_help = "\
Examples:
  rewind inspect ls --status fail --limit 20
  rewind inspect where a1b2c3d4 --step 14
  rewind inspect events a1b2c3d4 --from 4 --to 24
  rewind inspect diff pass0001 fail0001
  rewind inspect why-no-repro --target tests/test_app.py::test_fn
  rewind inspect slice --classpath build/classes/java/main --stack-trace-file crash.txt

See Also:
  rewind replay --help  Verify replay parity or fork/minimize a recorded run
  rewind prove --help   Generate a counterfactual proof from a failing run"
    )]
    Inspect(InspectArgs),

    /// Deterministically replay a recorded run, or branch/minimize with `fork`, `fork-sweep`, `minimize`.
    #[command(
        long_about = "\
Intent & Outcome:
  Deterministically re-execute a recorded run and verify SHA-256 `eventHash`
  parity (`identical=true` or `divergence` diagnostics), or branch/minimize schedules
  via `fork`, `fork-sweep`, and `minimize`.

How It Works:
  Replays recorded decisions in `schedule.bin` under the same cooperative
  runtime configuration and compares canonical `events.jsonl` hashes step-by-step.",
        after_help = "\
Examples:
  rewind replay a1b2c3d4
  rewind replay a1b2c3d4 --json
  rewind replay fork a1b2c3d4 14 --seed 1
  rewind replay fork-sweep a1b2c3d4 --from 10 --to 30
  rewind replay minimize a1b2c3d4 --max-runs 100

See Also:
  rewind inspect diff --help   Pinpoint first divergence between two runs
  rewind inspect where --help  Inspect thread/lock state at a failure or divergence step"
    )]
    Replay(ReplayTopArgs),

    /// Construct or `--verify` counterfactual causal proofs (`rewind-proof/v1`), or `prove build`.
    #[command(
        long_about = "\
Intent & Outcome:
  Construct a machine-verifiable 1-step counterfactual proof (`rewind-proof/v1`:
  `PROVEN_CAUSAL`, `PROVEN_PERTURBATION_CAUSAL`, or `PROVEN_INPUT_CAUSAL`) for a
  failing run, `--verify` an existing `proof.json` (`FIXED`), or run `rewind prove build`.

How It Works:
  Uses `--mode` (`auto`, `schedule`, `perturbation`, `env`) to search branch
  points, forks passing/failing twin runs with identical prefixes (optionally via
  `--snapshot-mode`), checks replay parity, and writes `proof.json`. Exit code 0 only for `FIXED`.",
        after_help = "\
Examples:
  rewind prove a1b2c3d4 --json
  rewind prove a1b2c3d4 --mode perturbation --max-probes 32
  rewind prove --verify .rewind-rt/runs/a1b2c3d4/proof.json --json
  rewind prove build --dir . --seeds 10 -- :sub-a:gen :sub-b:use

See Also:
  rewind inspect where --help  Inspect thread/lock state at the proven pivot step
  rewind repro --help          Run full capsule reproduction + automatic proof pipeline"
    )]
    Prove(ProveTopArgs),

    /// Delta-debug test orders, parallel collisions, task pairs, virtual time, or git history.
    #[command(
        long_about = "\
Intent & Outcome:
  Narrow multi-item failures to minimal causes: `order` (test-order pollution),
  `parallel` (parallel test collisions), `tasks` (Gradle task order), `time`
  (UTC epochs / `--queue-delay`), and `change` (git commit regression).

How It Works:
  Applies `ddmin` subset reduction or binary search while pruning intermediate passes;
  run `rewind bisect <subcommand> --help` for exact flags and examples.",
        after_help = "\
Examples:
  rewind bisect order -- test_a test_b test_c
  rewind bisect parallel --jobs 2 -- test_a test_b test_c
  rewind bisect tasks --dir . --passing-order :a,:b --failing-order :b,:a
  rewind bisect time --from-epoch 2024-01-01 --to-epoch 2030-01-01 -- tests/test_cert.py::test_expiry
  rewind bisect change --good v1.0.0 --bad HEAD -- ./gradlew test

See Also:
  rewind triage --help       Confirm root-cause bucket before bisecting
  rewind build check --help  Discover conflicting Gradle task pairs"
    )]
    Bisect(BisectArgs),

    /// Diagnose, shuffle, verify, audit, and diff Gradle builds (`check`, `diagnose`, `verify`, `classpath`, `syscalls`, `diff`).
    #[command(
        long_about = "\
Intent & Outcome:
  Diagnose failed Gradle builds, detect task-order conflicts, verify caches/inputs/
  config-cache/incremental compilation, audit JVM classpaths and build syscalls,
  and diff artifacts deterministically.

How It Works:
  Dispatches to `check`, `diagnose`, `verify` (`cache`, `inputs`, `config-cache`,
  `ic`), `classpath`, `syscalls`, or `diff` — run `rewind build <subcommand> --help`
  for details.",
        after_help = "\
Examples:
  rewind build diagnose --dir . --log build.log
  rewind build check --dir . --seeds 10 -- check
  rewind build verify cache --dir . -- assemble
  rewind build verify config-cache --dir . -- build
  rewind build classpath --dir . --json
  rewind build syscalls --dir . --syscall-log strace.log
  rewind build diff build/libs/a.jar build/libs/b.jar

See Also:
  rewind bisect tasks --help  Delta-debug conflicting Gradle task pairs
  rewind prove build --help   Prove minimal adjacent task swap causality"
    )]
    Build(BuildArgs),

    /// Classify a flaky/failing test, run ID, or log (`rewind triage`), or run `triage diff`.
    #[command(
        long_about = "\
Intent & Outcome:
  Classify why a test or run failed (`order_dependency`, `infrastructure`,
  `environment_failure`, `harness_error`, `outside_managed_boundary`,
  `statistical_hypothesis`, `concurrency_or_timing`, `deterministic_failure`,
  or `step_budget_exhausted`)
  and emit concrete `next:` commands (or run `rewind triage diff` against a patch).

How It Works:
  Inspects an existing stored run (`--run-id`), parses an offline build/test log
  (`--log`), or executes bounded live probes (isolated baseline, optional `--suite`
  comparison, and `--order-seeds`) while checking harness health and boundary
  coverage.",
        after_help = "\
Examples:
  rewind triage -- tests/test_counter.py::test_counter_buggy
  rewind triage --suite tests/test_suite.py -- tests/test_suite.py::test_victim
  rewind triage --run-id a1b2c3d4 --json
  rewind triage --log build.log --json
  rewind triage diff --git-range HEAD~1..HEAD --test-id com.acme.OrderTest#testPay

See Also:
  rewind check --help                 Deterministic schedule search across seeds
  rewind inspect why-no-repro --help  7-diagnostic control-plane analysis on no-repro
  rewind bisect order --help          Delta-debug test-order pollution into a pair"
    )]
    Triage(TriageTopArgs),

    /// Configure Rewind profilers, skills, snapshot diagnostics, and hermetic JDKs (`gradle`, `pytest`, `skills`, `doctor`, `jdk`).
    #[command(
        long_about = "\
Intent & Outcome:
  Manage Rewind's always-on Gradle and pytest hooks, interactive human skill/plugin
  installations, snapshot/VM capability diagnostics, and hermetic OpenJDK cache.

How It Works:
  Run `rewind setup <subcommand> --help` for `gradle`, `pytest`, `skills`,
  `doctor`, or `jdk`.",
        after_help = "\
Examples:
  rewind setup gradle --always-on --profile-tier tier1
  rewind setup pytest --dir . --always-on
  rewind setup skills
  rewind setup doctor --json
  rewind setup jdk --list --json

See Also:
  rewind repro --help  Reproduce captured always-on failure capsules
  rewind check --help  Run tests under cached `--jdk-vendor`/`--jdk-version`"
    )]
    Setup(SetupArgs),

    /// Wrap a Bazel test target (`--run_under`) with zero-pollution Rewind instrumentation and failure capture.
    #[command(
        hide = true,
        long_about = "\
Intent & Outcome:
  Execute a Bazel test binary under Rewind deterministic scheduling (`--seed`,
  `--strategy`) while upholding Bazel's remote-cache zero-pollution guarantee by
  writing `rewind-bazel-capsule.json` only on failure (or `--always-emit-report`).

How It Works:
  Sniffs the wrapped target command (`auto`, `jvm`, `python`), injects `-javaagent`
  plus `-Drewind.*` flags for JVM targets or `PYTHONPATH`/`REWIND_*` env vars for
  Python targets, forwards `--jvm-arg`/`--env`, and emits `TEST_UNDECLARED_OUTPUTS_DIR` capsules.",
        after_help = "\
Examples:
  bazel test //app:race_test --run_under=\"rewind bazel-wrap --seed 7 --strategy pct --\"
  rewind bazel-wrap --runtime jvm --seed 3 -- ./bazel-bin/app/race_test

See Also:
  rewind repro --help  Reproduce and localize a captured capsule failure
  rewind check --help  Run direct deterministic schedule sweeps outside Bazel"
    )]
    BazelWrap(BazelWrapArgs),
}

fn dispatch(cli: RewindUnifiedCli) -> anyhow::Result<i32> {
    match cli.command {
        RewindCommand::Check(args) => dispatch_check(&args),
        RewindCommand::Hunt(args) => match args.command {
            Some(HuntSubcommand::Scan(s)) => handle_scan(&s),
            Some(HuntSubcommand::Bytecode(b)) => handle_audit_bytecode(&b),
            None => handle_unleash(&args.unleash),
        },
        RewindCommand::Repro(args) => match args.command {
            Some(ReproSubcommand::Import(i)) => handle_import_failure(&i),
            None => handle_repro(&args.repro),
        },
        RewindCommand::Inspect(args) => match args.command {
            InspectSubcommand::Ls(a) => handle_ls_unified(&a),
            InspectSubcommand::Where(a) => handle_where(&a),
            InspectSubcommand::Events(a) => handle_events_unified(&a),
            InspectSubcommand::Diff(a) => handle_diff_runs(&a),
            InspectSubcommand::WhyNoRepro(a) => dispatch_why_no_repro(&a),
            InspectSubcommand::Slice(a) => handle_slice_crash(&a),
        },
        RewindCommand::Replay(args) => match args.command {
            Some(ReplaySubcommand::Fork(a)) => handle_fork_unified(&a),
            Some(ReplaySubcommand::ForkSweep(a)) => handle_fork_sweep_unified(&a),
            Some(ReplaySubcommand::Minimize(a)) => handle_minimize(&a),
            None => handle_replay_unified(&args.replay),
        },
        RewindCommand::Prove(args) => match args.command {
            Some(ProveSubcommand::Build(a)) => handle_prove_build(&a),
            None => handle_prove(&args.prove),
        },
        RewindCommand::Bisect(args) => match args.command {
            BisectSubcommand::Order(a) => handle_bisect_order(&a),
            BisectSubcommand::Parallel(a) => handle_bisect_parallel(&a),
            BisectSubcommand::Tasks(a) => handle_bisect_tasks(&a),
            BisectSubcommand::Time(a) => handle_bisect_time(&a),
            BisectSubcommand::Change(a) => handle_bisect_change(&a),
        },
        RewindCommand::Build(args) => match args.command {
            BuildSubcommand::Check(a) => handle_check_build(&a),
            BuildSubcommand::Diagnose(a) => handle_build_diagnose(&a),
            BuildSubcommand::Verify(v) => match v.command {
                BuildVerifySubcommand::Cache(a) => handle_verify_cache(&a),
                BuildVerifySubcommand::Inputs(a) => handle_verify_inputs(&a),
                BuildVerifySubcommand::ConfigCache(a) => handle_verify_config_cache(&a),
                BuildVerifySubcommand::Ic(a) => handle_verify_ic(&a),
            },
            BuildSubcommand::Classpath(a) => handle_audit_classpath(&a),
            BuildSubcommand::Syscalls(a) => handle_audit_build_syscalls(&a),
            BuildSubcommand::Diff(a) => handle_diff_artifacts(&a),
        },
        RewindCommand::Triage(args) => match args.command {
            Some(TriageSubcommand::Diff(a)) => handle_classify_diff(&a),
            None => dispatch_triage(&args.triage),
        },
        RewindCommand::Setup(args) => match args.command {
            SetupSubcommand::Gradle(a) => handle_install_gradle(&a),
            SetupSubcommand::Pytest(a) => handle_install_pytest(&a),
            SetupSubcommand::Skills(a) => handle_install_skills(&a),
            SetupSubcommand::Doctor(a) => handle_snapshot_doctor(&a),
            SetupSubcommand::Jdk(a) => handle_jdk_fetch(&a),
        },
        RewindCommand::BazelWrap(args) => handle_bazel_wrap(&args),
    }
}

fn runtime_arg_help_fallback(id: &str) -> Option<&'static str> {
    match id {
        "cp" => Some("JVM classpath entries separated by the platform path separator"),
        "agent_jar" => Some("Explicit path to `rewind-agent-all.jar`"),
        "junit" => Some("Launch JVM target via JUnit Platform / JUnitCore test runner"),
        "jvm_args" => Some("Extra JVM option passed to the target process (repeatable)"),
        "gradle_task" => {
            Some("Gradle test task name or path (e.g. `integrationTest` or `:app:integrationTest`)")
        }
        "gradle_args" => {
            Some("Extra Gradle CLI argument forwarded to the Gradle classpath probe (repeatable)")
        }
        "include_packages" => {
            Some("Package prefix to include in JVM bytecode instrumentation (repeatable)")
        }
        "exclude_packages" => {
            Some("Package prefix to exclude from JVM bytecode instrumentation (repeatable)")
        }
        "runner" => Some("Python execution mode (`auto`, `pytest`, or raw `script`)"),
        "preempt_on" => {
            Some("Python scheduler hook granularity (`shared-op`, `line`, or `instruction`)")
        }
        _ => None,
    }
}

fn enrich_runtime_arg_helps(cmd: &mut Command) {
    let updates: Vec<(String, &'static str)> = cmd
        .get_arguments()
        .filter(|arg| arg.get_help().is_none() && arg.get_long_help().is_none())
        .filter_map(|arg| {
            let id = arg.get_id().as_str();
            runtime_arg_help_fallback(id).map(|desc| (id.to_string(), desc))
        })
        .collect();
    for (id, desc) in updates {
        *cmd = std::mem::take(cmd).mut_arg(id, |arg| arg.help(desc));
    }
    for sub in cmd.get_subcommands_mut() {
        enrich_runtime_arg_helps(sub);
    }
}

fn finalize_check_exit(code: i32, json_mode: bool) -> i32 {
    let inconclusive = rewind_cli_common::commands::take_last_exhaustive_inconclusive_reason();
    if code == 0 {
        if let Some(reason) = inconclusive {
            if !json_mode {
                println!("exhaustive inconclusive: {reason}");
            }
            return rewind_cli_common::commands::CHECK_EXIT_INCONCLUSIVE;
        }
    }
    code
}

fn dispatch_check(args: &UnifiedCheckArgs) -> anyhow::Result<i32> {
    let _ = rewind_cli_common::commands::take_last_exhaustive_inconclusive_reason();
    let code = handle_check_unified(args)?;
    Ok(finalize_check_exit(code, args.check.json))
}

fn sanitize_why_no_repro_human_line(
    line: &str,
    runtime: rewind_core::schema::RuntimeKind,
) -> String {
    let mut out = line
        .replace("targetReached=Some(true)", "targetReached=true")
        .replace("targetReached=Some(false)", "targetReached=false")
        .replace("targetReached=None", "targetReached=unknown")
        .replace("CPUs=None", "CPUs=unknown");
    while let Some(start) = out.find("CPUs=Some(") {
        let after = start + "CPUs=Some(".len();
        let Some(close) = out[after..].find(')') else {
            break;
        };
        let replacement = format!("CPUs={}", &out[after..after + close]);
        out.replace_range(start..after + close + 1, &replacement);
    }
    if runtime == rewind_core::schema::RuntimeKind::Python {
        out = out.replace("jdk=", "python=");
    }
    out
}

fn infer_runtime_from_target_str(target: &str) -> rewind_core::schema::RuntimeKind {
    if target.ends_with(".py") || target.contains(".py::") || target.contains("::") {
        rewind_core::schema::RuntimeKind::Python
    } else {
        rewind_core::schema::RuntimeKind::Jvm
    }
}

fn resolve_why_no_repro_runtime_and_python_flag(
    args: &WhyNoReproArgs,
    report: &rewind_core::why_no_repro::WhyNoReproReport,
) -> (rewind_core::schema::RuntimeKind, Option<(&'static str, String)>) {
    if let Some(rid) = args.run_id.as_deref().or(report.run_id.as_deref()) {
        if let Ok((_, rec, _, _)) =
            rewind_core::store::resolve_store_for_run(rid, args.store.as_deref(), None)
        {
            let python_flag = rewind_cli_common::commands::infer_python_flag_from_records(
                std::slice::from_ref(&rec),
            );
            return (rec.runtime, python_flag);
        }
    }

    if let Ok(ls) = rewind_core::store::list_runs_across_stores(
        args.store.as_deref(),
        None,
        None,
        Some(report.target.as_str()),
        0,
    ) {
        if !ls.runs.is_empty() {
            let matching: Vec<rewind_core::schema::RunRecord> = ls
                .runs
                .iter()
                .filter(|r| r.target == report.target)
                .cloned()
                .collect();
            let slice = if matching.is_empty() {
                ls.runs.as_slice()
            } else {
                matching.as_slice()
            };
            if let Some(first) = slice.first() {
                let python_flag = rewind_cli_common::commands::infer_python_flag_from_records(slice);
                return (first.runtime, python_flag);
            }
        }
    }

    (infer_runtime_from_target_str(&report.target), None)
}

fn dispatch_why_no_repro(args: &WhyNoReproArgs) -> anyhow::Result<i32> {
    use rewind_cli_common::commands::{
        flush_ignoring_broken_pipe, normalize_why_no_repro_report, write_line_ignoring_broken_pipe,
    };

    let mut report = rewind_core::why_no_repro::inspect_why_no_repro_with(
        args.store.as_deref(),
        None,
        args.run_id.as_deref(),
        args.target.as_deref(),
        args.capsule.as_deref(),
        args.all_runs,
    )?;

    let (runtime, python_flag) = resolve_why_no_repro_runtime_and_python_flag(args, &report);
    normalize_why_no_repro_report(
        &mut report,
        runtime,
        args.store.as_deref(),
        None,
        python_flag.as_ref().map(|(f, v)| (*f, v.as_str())),
    );

    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    if args.json {
        let next = report.next_commands.clone();
        let val = pointers::attach_next_json(serde_json::to_value(&report)?, next);
        write_line_ignoring_broken_pipe(
            &mut out,
            format_args!("{}", serde_json::to_string_pretty(&val)?),
        )?;
    } else {
        for line in report.render_human_lines() {
            let cleaned = sanitize_why_no_repro_human_line(&line, runtime);
            if !write_line_ignoring_broken_pipe(&mut out, format_args!("{cleaned}"))? {
                flush_ignoring_broken_pipe(&mut out)?;
                return Ok(0);
            }
        }
        pointers::print_next_pointers(&mut out, &report.next_commands)?;
    }
    flush_ignoring_broken_pipe(&mut out)?;
    Ok(0)
}

const CLEAN_PASS_TRIAGE_SUMMARY: &str = "No failure observed during triage probes (baseline passed cleanly); run a wider schedule sweep to search for intermittent concurrency or timing bugs.";

fn is_clean_pass_triage(report: &rewind_core::triage::TriageReport) -> bool {
    report.category == rewind_core::triage::TriageCategory::ConcurrencyOrTiming
        && report.failing_run_id.is_none()
        && report.isolated_status == Some(rewind_core::schema::RunStatus::Pass)
        && !report.order_dependent
        && report.signatures.is_empty()
}

fn insert_flags_before_dashdash(cmd: &str, extra_flags: &[String]) -> String {
    if extra_flags.is_empty() {
        return cmd.to_string();
    }
    let joined = extra_flags.join(" ");
    if let Some(pos) = cmd.find(" -- ") {
        format!("{} {joined}{}", &cmd[..pos], &cmd[pos..])
    } else {
        format!("{cmd} {joined}")
    }
}

fn cmd_has_flag(cmd: &str, flag: &str) -> bool {
    let pre = cmd.split(" -- ").next().unwrap_or(cmd);
    pre.split_whitespace().any(|tok| {
        tok == flag || tok.starts_with(&format!("{flag}="))
    })
}

fn rewrite_triage_next_commands(
    commands: &mut [String],
    runtime: rewind_core::schema::RuntimeKind,
    python: &rewindpy_cli::PythonCliExtra,
    store: Option<&std::path::Path>,
) {
    for cmd in commands.iter_mut() {
        let is_check = cmd.starts_with("rewind check ");
        let is_bisect_order = cmd.starts_with("rewind bisect order ");
        let is_why_no_repro = cmd == "rewind inspect why-no-repro"
            || cmd.starts_with("rewind inspect why-no-repro ");
        if !(is_check || is_bisect_order || is_why_no_repro) {
            continue;
        }

        let mut extra = Vec::new();
        if (is_check || is_bisect_order) && runtime == rewind_core::schema::RuntimeKind::Python {
            if !cmd_has_flag(cmd, "--runtime") {
                extra.push("--runtime python".to_string());
            }
            if let Some(venv) = python.venv.as_ref() {
                if !cmd_has_flag(cmd, "--venv") && !cmd_has_flag(cmd, "--python") {
                    extra.push(format!(
                        "--venv {}",
                        pointers::shell_quote_arg(&venv.to_string_lossy())
                    ));
                }
            } else if let Some(py) = python.python.as_ref() {
                if !cmd_has_flag(cmd, "--python") && !cmd_has_flag(cmd, "--venv") {
                    extra.push(format!(
                        "--python {}",
                        pointers::shell_quote_arg(&py.to_string_lossy())
                    ));
                }
            }
        }
        if let Some(store_path) = store {
            if !cmd_has_flag(cmd, "--store") {
                extra.push(format!(
                    "--store {}",
                    pointers::shell_quote_arg(&store_path.to_string_lossy())
                ));
            }
        }

        if !extra.is_empty() {
            *cmd = insert_flags_before_dashdash(cmd, &extra);
        }
    }
}

fn format_triage_output(
    report: &rewind_core::triage::TriageReport,
    json_mode: bool,
) -> anyhow::Result<String> {
    let clean_pass = is_clean_pass_triage(report);
    if json_mode {
        let mut val = serde_json::to_value(report)?;
        if clean_pass {
            if let Some(obj) = val.as_object_mut() {
                obj.insert(
                    "category".to_string(),
                    serde_json::json!("no_failure_observed"),
                );
                obj.insert(
                    "summary".to_string(),
                    serde_json::json!(CLEAN_PASS_TRIAGE_SUMMARY),
                );
            }
        }
        let val = pointers::attach_next_json(val, report.next_commands.clone());
        return Ok(serde_json::to_string_pretty(&val)?);
    }

    let mut rendered = triage_cmd::render_triage_human(report);
    if clean_pass {
        rendered = rendered.replacen(
            "category=concurrency_or_timing",
            "category=no_failure_observed",
            1,
        );
        let mut lines: Vec<String> = rendered.lines().map(str::to_string).collect();
        for line in &mut lines {
            if line.starts_with("summary: ") {
                *line = format!("summary: {CLEAN_PASS_TRIAGE_SUMMARY}");
                break;
            }
        }
        rendered = lines.join("\n");
    }

    let mut lines: Vec<String> = if rendered.is_empty() {
        Vec::new()
    } else {
        rendered.lines().map(str::to_string).collect()
    };
    for cmd in &report.next_commands {
        lines.push(format!("next: {cmd}"));
    }
    Ok(lines.join("\n"))
}

struct PassiveTriageDispatchAdapter;

impl rewind_core::runner::WorkerAdapter for PassiveTriageDispatchAdapter {
    fn build_command(
        &self,
        _req: &rewind_core::runner::RunRequest,
        _config_path: &std::path::Path,
        _run_dir: &std::path::Path,
    ) -> anyhow::Result<rewind_core::runner::WorkerCommand> {
        anyhow::bail!("passive triage adapter cannot launch live worker processes")
    }
}

fn triage_unmanaged_block_ms_from_env() -> u64 {
    std::env::var("REWIND_UNMANAGED_BLOCK_MS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(2000)
}

fn triage_records_indicate_unloadable_target(records: &[rewind_core::schema::RunRecord]) -> bool {
    !records.is_empty()
        && records.iter().all(|r| {
            matches!(
                rewind_core::schema::classify_outcome(r),
                rewind_core::schema::OutcomeClass::TargetNotReached
                    | rewind_core::schema::OutcomeClass::HarnessError
            ) || rewind_core::triage::class_not_found_target(r).is_some()
        })
}

fn dispatch_triage(args: &TriageArgs) -> anyhow::Result<i32> {
    use anyhow::Context;
    use rewind_cli_common::cli::{
        parse_duration_ns, resolve_wall_timeout_ms, CheckArgs, CliGranularity, CliStrategy,
        PerturbationArgs,
    };
    use rewind_cli_common::commands::{
        flush_ignoring_broken_pipe, write_line_ignoring_broken_pipe, CliBackend,
    };
    use rewind_core::runner::{RunMode, RunRequest, WorkerAdapter};
    use rewind_core::schema::{
        RuntimeKind, StrategyKind, DEFAULT_LOCALE, DEFAULT_TIMEZONE, DEFAULT_VIRTUAL_CPUS,
    };
    use rewind_core::store::{resolve_store_dir, resolve_store_for_run, RunStore};
    use rewind_core::triage::{
        classify_triage_observations, run_triage, TriageObservations,
    };
    use rewindjvm_cli::JvmBackend;
    use rewindpy_cli::PythonBackend;

    if args.run_id.is_none() && args.log.is_none() && args.target.is_empty() {
        anyhow::bail!("triage requires at least one of --run-id, --log, or <TARGET>");
    }

    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let mut unloadable_target = false;

    let (mut report, runtime) = if let Some(rid) =
        args.run_id.as_deref().filter(|_| args.target.is_empty())
    {
        let (store, rec, _, _) = resolve_store_for_run(rid, args.store.as_deref(), None)?;
        unloadable_target = triage_records_indicate_unloadable_target(std::slice::from_ref(&rec));
        let wall_timeout_ms = resolve_wall_timeout_ms(args.wall_timeout.as_deref())?;
        let runtime = match args.runtime {
            commands::RuntimeChoice::Auto => rec.runtime,
            commands::RuntimeChoice::Jvm => RuntimeKind::Jvm,
            commands::RuntimeChoice::Python => RuntimeKind::Python,
        };
        let resolved = match runtime {
            RuntimeKind::Jvm => JvmBackend {
                extra: args.jvm.clone(),
            }
            .resolve_for_existing(&rec),
            RuntimeKind::Python => PythonBackend {
                extra: args.python.clone(),
            }
            .resolve_for_existing(&rec),
        };
        let (adapter, target_kind, preempt_on): (Box<dyn WorkerAdapter>, String, String) =
            match resolved {
                Ok(tuple) => tuple,
                Err(_) => (
                    Box::new(PassiveTriageDispatchAdapter),
                    "unknown".to_string(),
                    "line".to_string(),
                ),
            };
        let mut base_req = RunRequest {
            runtime: rec.runtime,
            target: rec.target.clone(),
            mode: RunMode::Check,
            strategy: rec.strategy,
            seed: rec.seed,
            depth: rec.depth,
            max_steps: rec.max_steps.max(1),
            timeout_virtual_ns: rec.timeout_virtual_ns,
            debug: false,
            inputs_hash: rec.inputs_hash.clone(),
            runtime_version: rec.runtime_version.clone(),
            unmanaged_block_ms: triage_unmanaged_block_ms_from_env(),
            target_kind,
            preempt_on,
            detect_external_io: rec.detect_external_io,
            fail_on_external_io: rec.fail_on_external_io,
            fault_inject: rec.fault_inject.clone(),
            granularity: if rec.granularity.is_empty() {
                "full".to_string()
            } else {
                rec.granularity.clone()
            },
            virtual_cpus: if rec.virtual_cpus == 0 {
                DEFAULT_VIRTUAL_CPUS
            } else {
                rec.virtual_cpus
            },
            timezone: if rec.timezone.is_empty() {
                DEFAULT_TIMEZONE.to_string()
            } else {
                rec.timezone.clone()
            },
            locale: if rec.locale.is_empty() {
                DEFAULT_LOCALE.to_string()
            } else {
                rec.locale.clone()
            },
            perturbations: rec.perturbations.clone(),
            pct_horizon: None,
            conflict_sites: Vec::new(),
            first_concurrent_step: None,
            last_concurrent_step: None,
            pass_fast: false,
            no_cache: true,
            wall_timeout_ms,
            forced_step: None,
            forced_tid: None,
            record_branch_points: false,
            port_isolation: false,
            port_range_base: None,
            port_range_size: None,
            netns: false,
            snapshot: rewind_core::snapshot::SnapshotRunConfig::default(),
            no_warm_pool: false,
        };
        if args.seed != 0 {
            base_req.seed = args.seed;
        }
        let req = triage_cmd::build_triage_request(base_req, args, Some(rec.run_id), cwd);
        (run_triage(&store, adapter.as_ref(), &req)?, runtime)
    } else if let Some(log_path) = args
        .log
        .as_deref()
        .filter(|_| args.target.is_empty() && args.run_id.is_none())
    {
        let content = std::fs::read_to_string(log_path)
            .with_context(|| format!("failed to read triage log {}", log_path.display()))?;
        let target = args
            .suite
            .clone()
            .unwrap_or_else(|| log_path.display().to_string());
        let runtime = commands::infer_check_runtime(
            args.runtime,
            &args.target,
            &args.jvm,
            &args.python,
            &cwd,
        );
        let obs = TriageObservations {
            target,
            suite_target: args.suite.clone(),
            suite_tests: Vec::new(),
            project_dir: cwd,
            runs_executed: 0,
            isolated_run: None,
            suite_run: None,
            order_runs: Vec::new(),
            schedule_runs: Vec::new(),
            entropy_runs: Vec::new(),
            extra_log: Some((log_path.display().to_string(), content)),
            prior_runs: Vec::new(),
        };
        (classify_triage_observations(&obs), runtime)
    } else {
        let timeout_virtual_ns = parse_duration_ns(&args.timeout_virtual)?;
        let wall_timeout_ms = resolve_wall_timeout_ms(args.wall_timeout.as_deref())?;
        let runtime = commands::infer_check_runtime(
            args.runtime,
            &args.target,
            &args.jvm,
            &args.python,
            &cwd,
        );
        let check_args = CheckArgs {
            seeds: 1,
            seed: args.seed,
            strategy: CliStrategy::Pct,
            depth: 3,
            max_preemptions: 2,
            max_steps: args.max_steps,
            timeout_virtual: args.timeout_virtual.clone(),
            wall_timeout: args.wall_timeout.clone(),
            granularity: CliGranularity::Full,
            keep_passing: 1,
            jobs: Some(1),
            debug: false,
            store: args.store.clone(),
            json: false,
            junit_xml: None,
            no_analyze: true,
            no_cache: true,
            replay_failures_first: Some(false),
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            all_deterministic: false,
            port_isolation: false,
            port_range_base: None,
            port_range_size: None,
            netns: false,
            no_warm_pool: false,
            perturbations: PerturbationArgs::default(),
            target: args.target.clone(),
        };
        let ctx = match runtime {
            RuntimeKind::Jvm => JvmBackend {
                extra: args.jvm.clone(),
            }
            .resolve_for_check(&check_args, timeout_virtual_ns)?,
            RuntimeKind::Python => PythonBackend {
                extra: args.python.clone(),
            }
            .resolve_for_check(&check_args, timeout_virtual_ns)?,
        };
        let base_req = RunRequest {
            runtime: ctx.runtime,
            target: ctx.target,
            mode: RunMode::Check,
            strategy: StrategyKind::Pct,
            seed: args.seed,
            depth: 3,
            max_steps: args.max_steps,
            timeout_virtual_ns,
            debug: false,
            inputs_hash: ctx.inputs_hash,
            runtime_version: ctx.runtime_version,
            unmanaged_block_ms: triage_unmanaged_block_ms_from_env(),
            target_kind: ctx.target_kind,
            preempt_on: ctx.preempt_on,
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            granularity: "full".to_string(),
            virtual_cpus: if ctx.virtual_cpus == 0 {
                DEFAULT_VIRTUAL_CPUS
            } else {
                ctx.virtual_cpus
            },
            timezone: if ctx.timezone.is_empty() {
                DEFAULT_TIMEZONE.to_string()
            } else {
                ctx.timezone
            },
            locale: if ctx.locale.is_empty() {
                DEFAULT_LOCALE.to_string()
            } else {
                ctx.locale
            },
            perturbations: ctx.perturbations,
            pct_horizon: None,
            conflict_sites: Vec::new(),
            first_concurrent_step: None,
            last_concurrent_step: None,
            pass_fast: false,
            no_cache: true,
            wall_timeout_ms,
            forced_step: None,
            forced_tid: None,
            record_branch_points: false,
            port_isolation: false,
            port_range_base: None,
            port_range_size: None,
            netns: false,
            snapshot: rewind_core::snapshot::SnapshotRunConfig::default(),
            no_warm_pool: false,
        };
        let store = RunStore::new(resolve_store_dir(args.store.as_deref()));
        let before_ids: std::collections::HashSet<String> = store
            .list_runs(None, None, usize::MAX)
            .unwrap_or_default()
            .into_iter()
            .map(|r| r.run_id)
            .collect();
        let req = triage_cmd::build_triage_request(base_req, args, None, cwd);
        let report = run_triage(&store, ctx.adapter.as_ref(), &req)?;
        let new_runs: Vec<rewind_core::schema::RunRecord> = store
            .list_runs(None, None, usize::MAX)
            .unwrap_or_default()
            .into_iter()
            .filter(|r| !before_ids.contains(&r.run_id))
            .collect();
        unloadable_target = triage_records_indicate_unloadable_target(&new_runs);
        (report, runtime)
    };

    rewrite_triage_next_commands(
        &mut report.next_commands,
        runtime,
        &args.python,
        args.store.as_deref(),
    );
    let formatted = format_triage_output(&report, args.json)?;
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    for line in formatted.lines() {
        if !write_line_ignoring_broken_pipe(&mut out, format_args!("{line}"))? {
            break;
        }
    }
    flush_ignoring_broken_pipe(&mut out)?;

    Ok(if unloadable_target { 1 } else { 0 })
}

/// Clear `global = true` on `rewind` subcommand args so parent JVM/Python options (e.g. on
/// `prove`, `hunt`, `triage`, `replay`) do not leak into child subcommands (`prove build`,
/// `hunt scan`, `triage diff`). Standalone `rewindjvm` / `rewindpy` keep `global = true`.
fn unglobalize_subcommand_args(cmd: &mut Command) {
    let global_ids: Vec<String> = cmd
        .get_arguments()
        .filter(|arg| arg.is_global_set())
        .map(|arg| arg.get_id().as_str().to_string())
        .collect();
    for id in global_ids {
        *cmd = std::mem::take(cmd).mut_arg(id, |a| a.global(false));
    }
    for sub in cmd.get_subcommands_mut() {
        unglobalize_subcommand_args(sub);
    }
}

fn cli_command() -> Command {
    let mut cmd = RewindUnifiedCli::command();
    for sub in cmd.get_subcommands_mut() {
        unglobalize_subcommand_args(sub);
    }
    enrich_runtime_arg_helps(&mut cmd);
    rewind_cli_common::cli::harden_trailing_target_args(&mut cmd);
    cmd
}

#[derive(Debug)]
struct CliParseError {
    exit_code: i32,
    message: String,
    is_stdout: bool,
}

fn extract_unknown_flag_token(
    err: &clap::Error,
    raw_args: &[std::ffi::OsString],
) -> Option<String> {
    if let Some(clap::error::ContextValue::String(s)) =
        err.get(clap::error::ContextKind::InvalidArg)
    {
        let t = s.trim();
        if t.starts_with('-') && t != "-" && t != "--" {
            return Some(t.to_string());
        }
    }
    let pre_end = raw_args
        .iter()
        .position(|a| a == std::ffi::OsStr::new("--"))
        .unwrap_or(raw_args.len());
    let err_text = err.to_string();
    raw_args
        .get(1..pre_end)
        .unwrap_or(&[])
        .iter()
        .filter_map(|a| a.to_str())
        .find(|a| a.starts_with("--") && err_text.contains(*a))
        .map(str::to_string)
}

fn parse_cli_from<I, T>(args: I) -> std::result::Result<RewindUnifiedCli, CliParseError>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString>,
{
    let raw_args: Vec<std::ffi::OsString> = args.into_iter().map(Into::into).collect();
    let cmd = cli_command();
    let matches = match cmd.clone().try_get_matches_from(&raw_args) {
        Ok(m) => m,
        Err(err) => {
            if err.kind() == clap::error::ErrorKind::UnknownArgument {
                if let Some(tok) = extract_unknown_flag_token(&err, &raw_args) {
                    return Err(CliParseError {
                        exit_code: 2,
                        message: format!(
                            "error: {}\n",
                            rewind_cli_common::cli::format_unknown_flag_error(&tok)
                        ),
                        is_stdout: false,
                    });
                }
            }
            let is_stdout = matches!(
                err.kind(),
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
            );
            return Err(CliParseError {
                exit_code: err.exit_code(),
                message: err.to_string(),
                is_stdout,
            });
        }
    };
    if let Some(tok) =
        rewind_cli_common::cli::find_unknown_flag_before_dashdash(&cmd, &matches, &raw_args)
    {
        return Err(CliParseError {
            exit_code: 2,
            message: format!(
                "error: {}\n",
                rewind_cli_common::cli::format_unknown_flag_error(&tok)
            ),
            is_stdout: false,
        });
    }
    let mut cli = RewindUnifiedCli::from_arg_matches(&matches).map_err(|err| CliParseError {
        exit_code: err.exit_code(),
        message: err.to_string(),
        is_stdout: false,
    })?;
    if let RewindCommand::Check(c) = &mut cli.command {
        c.check.apply_seeds_source(
            rewind_cli_common::cli::subcommand_arg_from_command_line(&matches, "check", "seeds"),
        );
    }
    Ok(cli)
}

fn args_request_json<S: AsRef<std::ffi::OsStr>>(raw_args: &[S]) -> bool {
    rewind_cli_common::cli::raw_args_request_json(raw_args)
}

fn format_cli_parse_error_json(err: &CliParseError) -> Option<String> {
    rewind_cli_common::cli::format_json_cli_error(err.exit_code, &err.message)
}

fn is_usage_error(err: &anyhow::Error) -> bool {
    let msg = format!("{err:#}");
    msg.contains("requires a <TARGET>")
        || msg.contains("requires <")
        || msg.contains("requires at least one of")
}

fn main() {
    let raw_args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    let json_mode = args_request_json(&raw_args);
    let cli = match parse_cli_from(raw_args) {
        Ok(cli) => cli,
        Err(e) => {
            if e.is_stdout {
                print!("{}", e.message);
            } else {
                if json_mode {
                    if let Some(json_str) = format_cli_parse_error_json(&e) {
                        println!("{json_str}");
                    }
                }
                eprint!("{}", e.message);
            }
            std::process::exit(e.exit_code);
        }
    };
    let code = match dispatch(cli) {
        Ok(c) => c,
        Err(err) => {
            let exit_code = if is_usage_error(&err) { 2 } else { 1 };
            if json_mode {
                if let Ok(json_str) = serde_json::to_string_pretty(&serde_json::json!({
                    "error": {
                        "kind": if exit_code == 2 { "usage_error" } else { "error" },
                        "message": format!("{err:#}"),
                    },
                    "next": [],
                })) {
                    println!("{json_str}");
                }
            }
            eprintln!("error: {err:#}");
            exit_code
        }
    };
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_all_10_verbs_and_subcommands() {
        cli_command().debug_assert();

        // Check with absorbed modes
        assert!(matches!(
            parse_cli_from([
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
            .unwrap()
            .command,
            RewindCommand::Check(_)
        ));
        assert!(matches!(
            parse_cli_from([
                "rewind",
                "check",
                "--confirm",
                "abcd1234",
                "--attempts",
                "4",
                "--json",
            ])
            .unwrap()
            .command,
            RewindCommand::Check(_)
        ));
        assert!(matches!(
            parse_cli_from([
                "rewind",
                "check",
                "--sleep-sweep",
                "--",
                "tests/test_sleep.py::test_a",
            ])
            .unwrap()
            .command,
            RewindCommand::Check(_)
        ));
        assert!(matches!(
            parse_cli_from([
                "rewind",
                "check",
                "--sweep-queue-delay",
                "--queue-delay-min-ms",
                "0",
                "--queue-delay-max-ms",
                "1000",
                "--",
                "t.py",
            ])
            .unwrap()
            .command,
            RewindCommand::Check(_)
        ));
        assert!(matches!(
            parse_cli_from([
                "rewind",
                "check",
                "--sweep-env",
                "--all-factors",
                "--",
                "tests/test_env.py::test_a",
            ])
            .unwrap()
            .command,
            RewindCommand::Check(_)
        ));

        let p13 = parse_cli_from([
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

        let p14 = parse_cli_from([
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

        // Verify all 10 visible top-level commands (+ hidden bazel-wrap) and every subcommand parse cleanly.
        let parse_cases: &[(&[&str], fn(&RewindCommand) -> bool)] = &[
            (&["rewind", "check", "--strategy", "exhaustive", "--max-preemptions", "2", "--", "t.py"], |c| matches!(c, RewindCommand::Check(_))),
            (&["rewind", "hunt", "--dir", ".", "--budget", "16", "--seed", "7", "--json"], |c| matches!(c, RewindCommand::Hunt(h) if h.command.is_none())),
            (&["rewind", "hunt", "scan", "--dir", ".", "--limit", "20", "--json"], |c| matches!(c, RewindCommand::Hunt(h) if matches!(h.command, Some(HuntSubcommand::Scan(_))))),
            (&["rewind", "hunt", "bytecode", "--project-dir", ".", "--gradle", "--json"], |c| matches!(c, RewindCommand::Hunt(h) if matches!(h.command, Some(HuntSubcommand::Bytecode(_))))),
            (&["rewind", "repro", "--last", "--dir", ".", "--seeds", "50", "--json"], |c| matches!(c, RewindCommand::Repro(r) if r.command.is_none())),
            (&["rewind", "repro", "import", "--log", "AssertionError: boom", "--json"], |c| matches!(c, RewindCommand::Repro(r) if matches!(r.command, Some(ReproSubcommand::Import(_))))),
            (&["rewind", "inspect", "ls"], |c| matches!(c, RewindCommand::Inspect(i) if matches!(i.command, InspectSubcommand::Ls(_)))),
            (&["rewind", "inspect", "where", "abcd1234"], |c| matches!(c, RewindCommand::Inspect(i) if matches!(i.command, InspectSubcommand::Where(_)))),
            (&["rewind", "inspect", "events", "abcd1234", "--tid", "T1", "--from", "1", "--to", "20"], |c| matches!(c, RewindCommand::Inspect(i) if matches!(i.command, InspectSubcommand::Events(_)))),
            (&["rewind", "inspect", "diff", "abcd1111", "efgh2222", "--context", "3", "--json"], |c| matches!(c, RewindCommand::Inspect(i) if matches!(i.command, InspectSubcommand::Diff(_)))),
            (&["rewind", "inspect", "why-no-repro", "abcd1234", "--capsule", "c.json", "--json", "--all-runs"], |c| matches!(c, RewindCommand::Inspect(i) if matches!(i.command, InspectSubcommand::WhyNoRepro(ref a) if a.all_runs))),
            (&["rewind", "inspect", "slice", "--classpath", "build/classes", "--stack-trace", "NPE", "--json"], |c| matches!(c, RewindCommand::Inspect(i) if matches!(i.command, InspectSubcommand::Slice(_)))),
            (&["rewind", "replay", "abcd1234", "--json"], |c| matches!(c, RewindCommand::Replay(r) if r.command.is_none())),
            (&["rewind", "replay", "fork", "abcd1234", "10", "--strategy", "starve"], |c| matches!(c, RewindCommand::Replay(r) if matches!(r.command, Some(ReplaySubcommand::Fork(ref f)) if f.fork.strategy == Some(rewind_cli_common::cli::CliStrategy::Starve)))),
            (&["rewind", "replay", "fork-sweep", "a1b2c3d4", "--from", "10", "--to", "30", "--stride", "2", "--seeds", "3", "--strategy", "pct-sync", "--keep-going", "--jobs", "2", "--json"], |c| matches!(c, RewindCommand::Replay(r) if matches!(r.command, Some(ReplaySubcommand::ForkSweep(_))))),
            (&["rewind", "replay", "minimize", "abcd1111", "--max-runs", "40", "--runtime", "python", "--json"], |c| matches!(c, RewindCommand::Replay(r) if matches!(r.command, Some(ReplaySubcommand::Minimize(_))))),
            (&["rewind", "prove", "abcd1234", "--mode", "schedule", "--json"], |c| matches!(c, RewindCommand::Prove(p) if p.command.is_none())),
            (&["rewind", "prove", "--verify", "proof.json", "--json"], |c| matches!(c, RewindCommand::Prove(p) if p.command.is_none() && p.prove.verify.is_some())),
            (&["rewind", "prove", "build", "--dir", ".", "--passing-order", ":a,:b", "--failing-order", ":b,:a", "--json"], |c| matches!(c, RewindCommand::Prove(p) if matches!(p.command, Some(ProveSubcommand::Build(_))))),
            (&["rewind", "bisect", "order", "--runtime", "python", "--test-order-seed", "42", "--victim", "test_victim", "--clock-chaos", "--max-runs", "25", "--", "test_a", "test_victim"], |c| matches!(c, RewindCommand::Bisect(b) if matches!(b.command, BisectSubcommand::Order(_)))),
            (&["rewind", "bisect", "parallel", "--jobs", "4", "--max-runs", "80", "--strategy", "conflict", "--clock-chaos", "--clock-epoch", "leap_day", "--listdir-shuffle", "--hermetic-fs", "--fail-on-unhermetic-fs", "--scrub-env", "--gc-chaos", "--test-order-seed", "7", "--check-state-leak", "--detect-subprocess", "--detect-lock-cycles", "--detect-races", "--check-resource-leaks", "--cancel-chaos", "--seed-entropy", "--json", "--", "test_a", "test_b"], |c| matches!(c, RewindCommand::Bisect(b) if matches!(b.command, BisectSubcommand::Parallel(_)))),
            (&["rewind", "bisect", "tasks", "--passing-order", ":a,:b", "--failing-order", ":b,:a", "--json"], |c| matches!(c, RewindCommand::Bisect(b) if matches!(b.command, BisectSubcommand::Tasks(_)))),
            (&["rewind", "bisect", "time", "--from-epoch", "2024-01-01", "--to-epoch", "2026-01-01", "--probe-presets", "--", "t.py"], |c| matches!(c, RewindCommand::Bisect(b) if matches!(b.command, BisectSubcommand::Time(_)))),
            (&["rewind", "bisect", "time", "--queue-delay", "--queue-delay-max-ms", "500", "--", "t.py"], |c| matches!(c, RewindCommand::Bisect(b) if matches!(b.command, BisectSubcommand::Time(_)))),
            (&["rewind", "bisect", "change", "--good", "HEAD~1", "--bad", "HEAD", "--", "true"], |c| matches!(c, RewindCommand::Bisect(b) if matches!(b.command, BisectSubcommand::Change(_)))),
            (&["rewind", "build", "check", "--seeds", "5", "--", "build"], |c| matches!(c, RewindCommand::Build(b) if matches!(b.command, BuildSubcommand::Check(_)))),
            (&["rewind", "build", "diagnose", "--dir", ".", "--log", "build.log", "--bytecode-lint", "--json"], |c| matches!(c, RewindCommand::Build(b) if matches!(b.command, BuildSubcommand::Diagnose(_)))),
            (&["rewind", "build", "verify", "cache", "--dir", ".", "--output-path", "a.jar", "--", "build"], |c| matches!(c, RewindCommand::Build(b) if matches!(b.command, BuildSubcommand::Verify(ref v) if matches!(v.command, BuildVerifySubcommand::Cache(_))))),
            (&["rewind", "build", "verify", "inputs", "--dir", ".", "--sandbox", "symlink", "--", ":compileJava"], |c| matches!(c, RewindCommand::Build(b) if matches!(b.command, BuildSubcommand::Verify(ref v) if matches!(v.command, BuildVerifySubcommand::Inputs(_))))),
            (&["rewind", "build", "verify", "config-cache", "--dir", ".", "--problems", "warn", "--json", "--", "build"], |c| matches!(c, RewindCommand::Build(b) if matches!(b.command, BuildSubcommand::Verify(ref v) if matches!(v.command, BuildVerifySubcommand::ConfigCache(_))))),
            (&["rewind", "build", "verify", "ic", "--dir", ".", "--max-findings", "64", "--json", "--", "classes"], |c| matches!(c, RewindCommand::Build(b) if matches!(b.command, BuildSubcommand::Verify(ref v) if matches!(v.command, BuildVerifySubcommand::Ic(_))))),
            (&["rewind", "build", "classpath", "--cp", "a.jar:b.jar", "--symbol", "com.Foo#bar", "--json"], |c| matches!(c, RewindCommand::Build(b) if matches!(b.command, BuildSubcommand::Classpath(_)))),
            (&["rewind", "build", "syscalls", "--dir", ".", "--syscall-log", "strace.log", "--json"], |c| matches!(c, RewindCommand::Build(b) if matches!(b.command, BuildSubcommand::Syscalls(_)))),
            (&["rewind", "build", "diff", "a.jar", "b.jar", "--writers", "m.json", "--max-entries", "20", "--json"], |c| matches!(c, RewindCommand::Build(b) if matches!(b.command, BuildSubcommand::Diff(_)))),
            (&["rewind", "triage", "--log", "build.log", "--json"], |c| matches!(c, RewindCommand::Triage(t) if t.command.is_none())),
            (&["rewind", "triage", "--", "tests/test_a.py::test_x"], |c| matches!(c, RewindCommand::Triage(t) if t.command.is_none() && t.triage.target == ["tests/test_a.py::test_x"])),
            (&["rewind", "triage", "diff", "--diff-text", "--- a/Foo.java\n+++ b/Foo.java", "--test-id", "FooTest#t", "--json"], |c| matches!(c, RewindCommand::Triage(t) if matches!(t.command, Some(TriageSubcommand::Diff(_))))),
            (&["rewind", "setup", "gradle"], |c| matches!(c, RewindCommand::Setup(s) if matches!(s.command, SetupSubcommand::Gradle(_)))),
            (&["rewind", "setup", "pytest", "--dir", ".", "--status", "--json"], |c| matches!(c, RewindCommand::Setup(s) if matches!(s.command, SetupSubcommand::Pytest(_)))),
            (&["rewind", "setup", "skills", "--target", "claude", "--without-gradle", "--only", "debug"], |c| matches!(c, RewindCommand::Setup(s) if matches!(s.command, SetupSubcommand::Skills(_)))),
            (&["rewind", "setup", "skills", "--uninstall", "--target", "copilot"], |c| matches!(c, RewindCommand::Setup(s) if matches!(s.command, SetupSubcommand::Skills(ref a) if a.uninstall))),
            (&["rewind", "setup", "doctor", "--criu-vm", "rewind-criu", "--json"], |c| matches!(c, RewindCommand::Setup(s) if matches!(s.command, SetupSubcommand::Doctor(_)))),
            (&["rewind", "setup", "jdk", "--list", "--json"], |c| matches!(c, RewindCommand::Setup(s) if matches!(s.command, SetupSubcommand::Jdk(_)))),
            (&["rewind", "bazel-wrap", "--seed", "3", "--strategy", "pct", "--runtime", "jvm", "--", "app_test"], |c| matches!(c, RewindCommand::BazelWrap(_))),
        ];
        for (argv, pred) in parse_cases {
            let parsed = parse_cli_from(argv.iter().copied())
                .unwrap_or_else(|e| panic!("failed parsing {argv:?}: {e:?}"));
            assert!(pred(&parsed.command), "unexpected variant for {argv:?}");
        }

        // Ensure parent JVM/Python options do not leak onto `prove build`, `hunt scan`, or `triage diff`.
        assert!(parse_cli_from(["rewind", "prove", "build", "--cp", "a.jar"]).is_err());
        assert!(parse_cli_from(["rewind", "hunt", "scan", "--cp", "a.jar"]).is_err());
        assert!(parse_cli_from(["rewind", "triage", "diff", "--venv", ".venv"]).is_err());

        // Verify snapshot, VM, and hermetic JDK flags parse across subcommands.
        match parse_cli_from([
            "rewind",
            "prove",
            "abcd1234",
            "--snapshot-mode",
            "criu",
            "--criu-vm",
            "rewind-criu",
            "--snapshot-threshold-steps",
            "150",
        ])
        .unwrap()
        .command
        {
            RewindCommand::Prove(p) => {
                assert_eq!(
                    p.prove.snapshot.snapshot_mode,
                    rewind_cli_common::cli::CliSnapshotMode::Criu
                );
                assert_eq!(p.prove.snapshot.criu_vm.as_deref(), Some("rewind-criu"));
                assert_eq!(p.prove.snapshot.snapshot_threshold_steps, Some(150));
            }
            _ => panic!("expected prove"),
        }

        match parse_cli_from([
            "rewind",
            "replay",
            "fork",
            "abcd1234",
            "12",
            "--snapshot-mode",
            "turbo",
            "--criu-vm",
            "rewind-vm",
            "--snapshot-threshold-steps",
            "64",
            "--jdk-vendor",
            "temurin",
            "--jdk-version",
            "21",
        ])
        .unwrap()
        .command
        {
            RewindCommand::Replay(r) => match r.command {
                Some(ReplaySubcommand::Fork(f)) => {
                    assert_eq!(
                        f.fork.snapshot.snapshot_mode,
                        rewind_cli_common::cli::CliSnapshotMode::Turbo
                    );
                    assert_eq!(f.fork.snapshot.criu_vm.as_deref(), Some("rewind-vm"));
                    assert_eq!(f.fork.snapshot.snapshot_threshold_steps, Some(64));
                    assert_eq!(f.jvm.jdk_vendor, Some(rewindjvm_cli::CliJdkVendor::Temurin));
                    assert_eq!(f.jvm.jdk_version, Some(21));
                }
                other => panic!("expected replay fork, got {other:?}"),
            },
            _ => panic!("expected replay"),
        }

        match parse_cli_from([
            "rewind",
            "replay",
            "fork-sweep",
            "abcd1234",
            "--from",
            "0",
            "--to",
            "10",
            "--snapshot-mode",
            "vm",
            "--criu-vm",
            "rewind-vm",
            "--snapshot-threshold-steps",
            "80",
            "--jdk-vendor",
            "zulu-crac",
            "--jdk-version",
            "21",
        ])
        .unwrap()
        .command
        {
            RewindCommand::Replay(r) => match r.command {
                Some(ReplaySubcommand::ForkSweep(fs)) => {
                    assert_eq!(
                        fs.sweep.snapshot.snapshot_mode,
                        rewind_cli_common::cli::CliSnapshotMode::Vm
                    );
                    assert_eq!(fs.sweep.snapshot.criu_vm.as_deref(), Some("rewind-vm"));
                    assert_eq!(fs.sweep.snapshot.snapshot_threshold_steps, Some(80));
                    assert_eq!(
                        fs.jvm.jdk_vendor,
                        Some(rewindjvm_cli::CliJdkVendor::ZuluCrac)
                    );
                    assert_eq!(fs.jvm.jdk_version, Some(21));
                }
                other => panic!("expected replay fork-sweep, got {other:?}"),
            },
            _ => panic!("expected replay"),
        }

        match parse_cli_from([
            "rewind",
            "replay",
            "minimize",
            "abcd1234",
            "--snapshot-mode",
            "turbo",
            "--criu-vm",
            "rewind-criu",
            "--snapshot-threshold-steps",
            "32",
            "--jdk-vendor",
            "corretto",
            "--jdk-version",
            "17",
        ])
        .unwrap()
        .command
        {
            RewindCommand::Replay(r) => match r.command {
                Some(ReplaySubcommand::Minimize(m)) => {
                    assert_eq!(
                        m.snapshot.snapshot_mode,
                        rewind_cli_common::cli::CliSnapshotMode::Turbo
                    );
                    assert_eq!(m.snapshot.criu_vm.as_deref(), Some("rewind-criu"));
                    assert_eq!(m.snapshot.snapshot_threshold_steps, Some(32));
                    assert_eq!(
                        m.jvm.jdk_vendor,
                        Some(rewindjvm_cli::CliJdkVendor::Corretto)
                    );
                    assert_eq!(m.jvm.jdk_version, Some(17));
                }
                other => panic!("expected replay minimize, got {other:?}"),
            },
            _ => panic!("expected replay"),
        }

        match parse_cli_from([
            "rewind",
            "build",
            "check",
            "--snapshot-mode",
            "vm",
            "--criu-vm",
            "rewind-linux",
            "--snapshot-threshold-steps",
            "200",
            "--vm-offline",
            "--jdk-vendor",
            "zulu-crac",
            "--jdk-version",
            "21",
            "--",
            "check",
        ])
        .unwrap()
        .command
        {
            RewindCommand::Build(b) => match b.command {
                BuildSubcommand::Check(cb) => {
                    assert_eq!(
                        cb.snapshot.snapshot_mode,
                        rewind_cli_common::cli::CliSnapshotMode::Vm
                    );
                    assert_eq!(cb.snapshot.criu_vm.as_deref(), Some("rewind-linux"));
                    assert_eq!(cb.snapshot.snapshot_threshold_steps, Some(200));
                    assert!(cb.vm_offline);
                    assert_eq!(
                        cb.jdk_vendor,
                        Some(rewindjvm_cli::CliJdkVendor::ZuluCrac)
                    );
                    assert_eq!(cb.jdk_version, Some(21));
                }
                other => panic!("expected build check, got {other:?}"),
            },
            _ => panic!("expected build"),
        }

        match parse_cli_from([
            "rewind",
            "build",
            "verify",
            "inputs",
            "--vm",
            "--vm-offline",
            "--criu-vm",
            "lima-sandbox",
            "--",
            ":compileJava",
        ])
        .unwrap()
        .command
        {
            RewindCommand::Build(b) => match b.command {
                BuildSubcommand::Verify(v) => match v.command {
                    BuildVerifySubcommand::Inputs(vi) => {
                        assert!(vi.vm);
                        assert!(vi.vm_offline);
                        assert_eq!(vi.criu_vm.as_deref(), Some("lima-sandbox"));
                    }
                    other => panic!("expected build verify inputs, got {other:?}"),
                },
                other => panic!("expected build verify, got {other:?}"),
            },
            _ => panic!("expected build"),
        }

        match parse_cli_from([
            "rewind",
            "build",
            "syscalls",
            "--vm",
            "--criu-vm",
            "lima-strace",
            "--",
            ":compileJava",
        ])
        .unwrap()
        .command
        {
            RewindCommand::Build(b) => match b.command {
                BuildSubcommand::Syscalls(ab) => {
                    assert!(ab.vm);
                    assert_eq!(ab.criu_vm.as_deref(), Some("lima-strace"));
                }
                other => panic!("expected build syscalls, got {other:?}"),
            },
            _ => panic!("expected build"),
        }

        match parse_cli_from([
            "rewind",
            "check",
            "--runtime",
            "jvm",
            "--jdk-vendor",
            "microsoft",
            "--jdk-version",
            "25",
            "--",
            "com.example.MyTest#test",
        ])
        .unwrap()
        .command
        {
            RewindCommand::Check(c) => {
                assert_eq!(
                    c.jvm.jdk_vendor,
                    Some(rewindjvm_cli::CliJdkVendor::Microsoft)
                );
                assert_eq!(c.jvm.jdk_version, Some(25));
            }
            _ => panic!("expected check"),
        }

        assert!(matches!(
            parse_cli_from([
                "rewind",
                "prove",
                "abcd1234",
                "--unmanaged",
                "adopt",
                "--executor-descriptors",
                "exec.json",
                "--queue-delay-max-ms",
                "100",
                "--fault-spec",
                "http:api.example.com=503",
            ])
            .unwrap()
            .command,
            RewindCommand::Prove(_)
        ));

        match parse_cli_from([
            "rewind",
            "check",
            "--strategy",
            "pos",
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
            "tests/test_pos.py::test_x",
        ])
        .unwrap()
        .command
        {
            RewindCommand::Check(c) => {
                assert_eq!(c.check.strategy, rewind_cli_common::cli::CliStrategy::Pos);
                assert!(c.check.perturbations.sql_row_shuffle);
                assert!(c.check.perturbations.detect_fs_case_mismatch);
                assert!(c.check.perturbations.check_obstruction_freedom);
                assert!(c.check.perturbations.tz_chaos);
                assert!(c.check.perturbations.locale_chaos);
                assert!(c.check.perturbations.fs_chaos);
                assert!(c.check.perturbations.dns_chaos);
                assert!(c.check.perturbations.net_record);
                assert!(c.check.perturbations.net_replay);
                assert!(c.check.perturbations.propagate_children);
            }
            _ => panic!("expected check"),
        }

        match parse_cli_from([
            "rewind",
            "check",
            "--strategy",
            "trust",
            "--",
            "tests/test_trust.py::test_x",
        ])
        .unwrap()
        .command
        {
            RewindCommand::Check(c) => {
                assert_eq!(c.check.strategy, rewind_cli_common::cli::CliStrategy::Trust);
            }
            _ => panic!("expected check"),
        }
    }

    #[test]
    fn help_includes_intent_mechanism_and_examples_for_all_subcommands() {
        let mut root = cli_command();
        let top_help = root.render_long_help().to_string();
        assert!(
            top_help.contains("Workflow Overview:")
                && top_help.contains("Quick Start")
                && top_help.contains("rewind <command> --help"),
            "top-level --help missing SOT index sections:\n{top_help}"
        );
        for stale in [
            "--spurious-wakeups",
            "--detect-lock-cycles",
            "bazel-wrap",
            "install-maven",
            "audit-relocatability",
        ] {
            assert!(
                !top_help.contains(stale),
                "top-level --help contains unexpected `{stale}`:\n{top_help}"
            );
        }

        let visible_top: Vec<String> = root
            .get_subcommands()
            .filter(|s| !s.is_hide_set() && s.get_name() != "help")
            .map(|s| s.get_name().to_string())
            .collect();
        let expected_top = [
            "check", "hunt", "repro", "inspect", "replay", "prove", "bisect", "build", "triage",
            "setup",
        ];
        assert_eq!(visible_top.len(), 10, "visible={visible_top:?}");
        for name in expected_top {
            assert!(
                visible_top.contains(&name.to_string()),
                "missing visible top-level verb `{name}` in {visible_top:?}"
            );
            assert!(
                top_help.contains(name),
                "top-level --help missing `{name}`:\n{top_help}"
            );
        }

        fn assert_cmd_help(path: &[&str], cmd: &mut Command) {
            let full = format!("rewind {}", path.join(" "));
            let help = cmd.render_long_help().to_string();
            for section in ["Intent & Outcome:", "How It Works:", "Examples", "See Also:"] {
                assert!(
                    help.contains(section),
                    "`{full} --help` missing `{section}`:\n{help}"
                );
            }
            for arg in cmd.get_arguments() {
                if arg.is_hide_set() {
                    continue;
                }
                let id = arg.get_id().as_str();
                if matches!(id, "help" | "version") {
                    continue;
                }
                if arg.get_long().is_some() || arg.get_short().is_some() {
                    assert!(
                        arg.get_help().is_some() || arg.get_long_help().is_some(),
                        "`{full} --help` option `{id}` has empty help text"
                    );
                }
            }
            if path == ["build", "diagnose"] {
                for needle in ["--log", "--bytecode-lint", "[infra]", "[code]"] {
                    assert!(
                        help.contains(needle),
                        "`{full} --help` missing `{needle}`:\n{help}"
                    );
                }
            }
            if path == ["triage"] {
                for needle in [
                    "--run-id",
                    "--log",
                    "--suite",
                    "--order-seeds",
                    "order_dependency",
                    "infrastructure",
                    "environment_failure",
                    "harness_error",
                    "outside_managed_boundary",
                    "statistical_hypothesis",
                    "concurrency_or_timing",
                    "deterministic_failure",
                ] {
                    assert!(
                        help.contains(needle),
                        "`{full} --help` missing `{needle}`:\n{help}"
                    );
                }
            }
            if path == ["check"] {
                for needle in [
                    "--strategy all",
                    "--all-deterministic",
                    "--strategy exhaustive --max-preemptions",
                    "--strategy guided",
                    "--shuffle-classpath",
                    "--gradle-task",
                    "clustering",
                    "starve",
                    "--spurious-wakeups",
                    "--stale-reads",
                    "--timeout-chaos",
                    "--interrupt-chaos",
                    "--unmanaged",
                    "--executor-descriptors",
                    "--queue-delay-max-ms",
                    "--port-isolation",
                    "--netns",
                    "--fault-spec",
                    "--no-warm-pool",
                    "--replay-failures-first",
                    "`surgical` (needs `--target-bci-set`)",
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
                    "--confirm",
                    "--sleep-sweep",
                    "--sweep-queue-delay",
                    "--sweep-env",
                ] {
                    assert!(
                        help.contains(needle),
                        "`rewind check --help` missing `{needle}`:\n{help}"
                    );
                }
            }
            if path == ["build", "check"] || path == ["prove", "build"] {
                assert!(
                    help.contains("--targeted"),
                    "`{full} --help` missing `--targeted`:\n{help}"
                );
            }
            if path == ["build", "diff"] {
                for needle in [
                    "--writers",
                    "entry_order",
                    "timestamp",
                    "permissions",
                    "embedded_absolute_path",
                    "embedded_hostname_or_user",
                    "reordered_lines",
                    "lambda_numbering",
                    "content_diff",
                ] {
                    assert!(
                        help.contains(needle),
                        "`{full} --help` missing `{needle}`:\n{help}"
                    );
                }
            }
            for sub in cmd.get_subcommands_mut() {
                if sub.is_hide_set() || sub.get_name() == "help" {
                    continue;
                }
                let mut child_path: Vec<&str> = path.to_vec();
                let name = sub.get_name().to_string();
                child_path.push(Box::leak(name.into_boxed_str()));
                assert_cmd_help(&child_path, sub);
            }
        }

        for name in expected_top {
            let sub = root
                .find_subcommand_mut(name)
                .unwrap_or_else(|| panic!("missing subcommand {name}"));
            assert_cmd_help(&[name], sub);
        }
    }

    #[test]
    fn cli_parses_check_gradle_task_and_enriches_help() {
        let parsed = RewindUnifiedCli::try_parse_from([
            "rewind",
            "check",
            "--gradle-task",
            ":app:integrationTest",
            "--",
            "com.example.AppTest#testIt",
        ])
        .unwrap();
        match parsed.command {
            RewindCommand::Check(c) => {
                assert_eq!(
                    c.jvm.gradle_task.as_deref(),
                    Some(":app:integrationTest")
                );
            }
            other => panic!("expected Check command, got {other:?}"),
        }

        let mut root = cli_command();
        let check_cmd = root.find_subcommand_mut("check").expect("check subcommand");
        let help = check_cmd.render_long_help().to_string();
        assert!(help.contains("--gradle-task"), "help={help}");
    }

    #[test]
    fn unknown_flags_before_dashdash_rejected_with_exit_2_across_all_subcommands() {
        let paths: &[&[&str]] = &[
            &["triage"],
            &["check"],
            &["bisect", "order"],
            &["bisect", "parallel"],
            &["bisect", "tasks"],
            &["bisect", "time"],
            &["prove", "build"],
            &["build", "check"],
            &["build", "verify", "cache"],
            &["build", "verify", "inputs"],
            &["build", "syscalls"],
            &["bazel-wrap"],
        ];

        for path in paths {
            let mut argv1 = vec!["rewind"];
            argv1.extend_from_slice(path);
            argv1.push("--bogus-flag-xyz");
            let err1 = parse_cli_from(argv1)
                .expect_err(&format!("expected unknown flag rejection for `{path:?}`"));
            assert_eq!(err1.exit_code, 2, "path={path:?} err={err1:?}");
            assert!(
                err1.message.contains("unknown flag '--bogus-flag-xyz'"),
                "path={path:?} msg={}",
                err1.message
            );
            assert!(
                err1.message.contains("after '--'"),
                "path={path:?} msg={}",
                err1.message
            );

            let mut argv2 = vec!["rewind"];
            argv2.extend_from_slice(path);
            argv2.push("SomeTarget");
            argv2.push("--bogus-flag-xyz");
            let err2 = parse_cli_from(argv2).expect_err(&format!(
                "expected trailing unknown flag rejection for `{path:?}`"
            ));
            assert_eq!(err2.exit_code, 2, "path={path:?} err={err2:?}");
            assert!(
                err2.message.contains("unknown flag '--bogus-flag-xyz'"),
                "path={path:?} msg={}",
                err2.message
            );
            assert!(
                err2.message.contains("after '--'"),
                "path={path:?} msg={}",
                err2.message
            );

            let mut argv_ok = vec!["rewind"];
            argv_ok.extend_from_slice(path);
            argv_ok.extend_from_slice(&["--", "-k", "foo"]);
            assert!(
                parse_cli_from(argv_ok).is_ok(),
                "expected `-- -k foo` to parse for `{path:?}`"
            );
        }
    }

    #[test]
    fn triage_unloadable_target_exit_code_is_nonzero() {
        use rewind_core::schema::{
            BlockerInfo, PerturbationConfig, RunRecord, RunStatus, RuntimeKind, StrategyKind,
            DEFAULT_LOCALE, DEFAULT_TIMEZONE, DEFAULT_VIRTUAL_CPUS,
        };

        let make_rec = |id: &str, status: RunStatus, target_reached: Option<bool>| RunRecord {
            format_version: 1,
            run_id: id.to_string(),
            runtime: RuntimeKind::Jvm,
            runtime_version: "21".to_string(),
            target: "com.example.MissingTest#testIt".to_string(),
            command: vec!["java".to_string()],
            inputs_hash: "sha256:00".to_string(),
            strategy: StrategyKind::Pct,
            seed: 0,
            depth: 3,
            max_steps: 1000,
            timeout_virtual_ns: 1_000_000,
            parent_run_id: None,
            fork_from_step: None,
            status,
            exit_code: if status.is_pass() { 0 } else { 1 },
            steps: 0,
            virtual_time_ns: 0,
            event_count: 0,
            event_hash: String::new(),
            failure: None,
            started_at_utc: "2026-12-13T00:00:00Z".to_string(),
            duration_ms: 1,
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            granularity: "full".to_string(),
            virtual_cpus: DEFAULT_VIRTUAL_CPUS,
            timezone: DEFAULT_TIMEZONE.to_string(),
            locale: DEFAULT_LOCALE.to_string(),
            replayable: Some(true),
            unmanaged_threads_observed: None,
            unmanaged_thread_names: None,
            target_reached,
            target_name: None,
            target_entry: None,
            assertion_entry: None,
            causal_boundary_reached: None,
            valid_completion: None,
            first_blocker: None,
            fault_telemetry: None,
            perturbation_induced: None,
            perturbation_kind: None,
            signature_matched: None,
            matched_signature: None,
            perturbations: PerturbationConfig::default(),
        };

        let mut cnf = make_rec("cnf1", RunStatus::Fail, Some(false));
        cnf.first_blocker = Some(BlockerInfo {
            phase: "setup".to_string(),
            class_name: Some("com.example.MissingTest".to_string()),
            exception_type: Some("java.lang.ClassNotFoundException".to_string()),
            message: "com.example.MissingTest".to_string(),
            stack_top: None,
        });

        let harness_err = make_rec("he1", RunStatus::HarnessError, Some(false));
        let mut normal_fail = make_rec("fail1", RunStatus::Fail, Some(true));
        normal_fail.steps = 5;
        let mut normal_pass = make_rec("pass1", RunStatus::Pass, Some(true));
        normal_pass.steps = 5;

        assert!(!triage_records_indicate_unloadable_target(&[]));
        assert!(triage_records_indicate_unloadable_target(&[cnf.clone()]));
        assert!(triage_records_indicate_unloadable_target(&[
            harness_err.clone()
        ]));
        assert!(triage_records_indicate_unloadable_target(&[
            cnf.clone(),
            harness_err
        ]));
        assert!(!triage_records_indicate_unloadable_target(&[normal_fail]));
        assert!(!triage_records_indicate_unloadable_target(&[
            normal_pass.clone()
        ]));
        assert!(!triage_records_indicate_unloadable_target(&[
            cnf,
            normal_pass
        ]));
    }

    fn split_shell_words_for_test(cmd: &str) -> Vec<String> {
        let mut words = Vec::new();
        let mut cur = String::new();
        let mut in_single = false;
        for c in cmd.chars() {
            if in_single {
                if c == '\'' {
                    in_single = false;
                } else {
                    cur.push(c);
                }
            } else if c == '\'' {
                in_single = true;
            } else if c.is_whitespace() {
                if !cur.is_empty() {
                    words.push(std::mem::take(&mut cur));
                }
            } else {
                cur.push(c);
            }
        }
        if !cur.is_empty() {
            words.push(cur);
        }
        words
    }

    #[test]
    fn import_failure_sanitizes_fqcn_volatile_assertions_tasks_flags_and_display() {
        use rewind_core::capsule_v2::FlakeAxis;
        use rewind_core::import_failure::import_from_log;

        // 1. Gradle test-fail log: FQCN recovery + volatile numeric assertion removal + parseable check cmd
        let test_log = "\
> Task :test FAILED
CounterTest > counterBuggy() FAILED
    org.opentest4j.AssertionFailedError: expected: <20> but was: <19>
        at dev.rewind.examples.CounterTest.counterBuggy(CounterTest.java:42)
";
        let mut item1 = import_from_log(test_log).expect("import test_log");
        wave3_cmds::sanitize_imported_failure(&mut item1);
        assert_eq!(
            item1.capsule.failure_anchor.target_id,
            "dev.rewind.examples.CounterTest#counterBuggy"
        );
        assert!(
            item1
                .expected_signature
                .assertion_contains
                .iter()
                .all(|a| !a.contains("<20>") && !a.contains("<19>")),
            "volatile numbers leaked into assertion_contains: {:?}",
            item1.expected_signature.assertion_contains
        );
        let next1 = wave3_cmds::build_import_failure_next(
            Some(&item1),
            None,
            Some(std::path::Path::new("cap.bin")),
            None,
        );
        let check_cmd1 = next1
            .iter()
            .find(|c| c.starts_with("rewind check "))
            .expect("expected rewind check in next1");
        assert!(
            check_cmd1.ends_with(" -- dev.rewind.examples.CounterTest#counterBuggy"),
            "check_cmd1={check_cmd1}"
        );
        assert!(
            parse_cli_from(split_shell_words_for_test(check_cmd1)).is_ok(),
            "failed to parse emitted command: {check_cmd1}"
        );

        // 2. Gradle compile-fail log: emits `rewind build diagnose` and NEVER `rewind check`
        let compile_log = "\
> Task :subproject-a:compileJava FAILED
Foo.java:5: error: cannot find symbol
";
        let mut item2 = import_from_log(compile_log).expect("import compile_log");
        wave3_cmds::sanitize_imported_failure(&mut item2);
        let next2 = wave3_cmds::build_import_failure_next(
            Some(&item2),
            Some(std::path::Path::new("build.log")),
            None,
            None,
        );
        assert!(
            next2.iter().any(|c| c.starts_with("rewind build diagnose ")),
            "expected rewind build diagnose in next2: {next2:?}"
        );
        assert!(
            !next2.iter().any(|c| c.starts_with("rewind check")),
            "unexpected rewind check in compile next2: {next2:?}"
        );

        // 3. Unknown target: clears flags and produces empty `next`
        let mut item3 = import_from_log("something went wrong without stack trace").expect("import unknown");
        item3.recommended_flags = vec!["--port-isolation".to_string()];
        wave3_cmds::sanitize_imported_failure(&mut item3);
        assert!(item3.recommended_flags.is_empty());
        assert!(wave3_cmds::build_import_failure_next(Some(&item3), None, None, None).is_empty());

        // 4. Timeout log: normalizes `--queue-delay` -> `--queue-delay-max-ms` and parses cleanly
        let timeout_log = "\
CounterTest > counterTimeout() FAILED
    java.net.SocketTimeoutException: Read timed out
        at dev.rewind.examples.CounterTest.counterTimeout(CounterTest.java:55)
";
        let mut item4 = import_from_log(timeout_log).expect("import timeout_log");
        wave3_cmds::sanitize_imported_failure(&mut item4);
        assert_eq!(item4.inferred_axis, Some(FlakeAxis::TimeOrDeadlineMargin));
        assert!(
            item4
                .recommended_flags
                .iter()
                .any(|f| f == "--queue-delay-max-ms"),
            "flags={:?}",
            item4.recommended_flags
        );
        assert!(
            !item4.recommended_flags.iter().any(|f| f == "--queue-delay"),
            "legacy --queue-delay leaked: {:?}",
            item4.recommended_flags
        );
        let next4 = wave3_cmds::build_import_failure_next(Some(&item4), None, None, None);
        let check_cmd4 = next4
            .iter()
            .find(|c| c.starts_with("rewind check "))
            .expect("expected rewind check in next4");
        assert!(
            parse_cli_from(split_shell_words_for_test(check_cmd4)).is_ok(),
            "failed to parse timeout check command: {check_cmd4}"
        );

        // 5. Text rendering prints `axis=none` / `axis=time_or_deadline_margin` with no Debug leak
        let lines = wave3_cmds::render_import_failure_lines(&[item1, item4], None, None, None);
        let joined = lines.join("\n");
        assert!(joined.contains("axis=none"), "lines=\n{joined}");
        assert!(
            joined.contains("axis=time_or_deadline_margin"),
            "lines=\n{joined}"
        );
        assert!(!joined.contains("Some("), "Debug leak in:\n{joined}");
        assert!(!joined.contains("None"), "Debug leak in:\n{joined}");
    }

    #[test]
    fn args_request_json_checks_before_dashdash_only() {
        let to_vec = |items: &[&str]| -> Vec<String> {
            items.iter().map(|s| (*s).to_string()).collect()
        };
        assert!(args_request_json(&to_vec(&[
            "rewind", "check", "--json", "--", "com.x.T#m"
        ])));
        assert!(args_request_json(&to_vec(&["rewind", "triage", "--json"])));
        assert!(!args_request_json(&to_vec(&[
            "rewind", "check", "--", "script.py", "--json"
        ])));
        assert!(!args_request_json(&to_vec(&["rewind", "check", "--", "t.py"])));
    }

    #[test]
    fn is_usage_error_matches_missing_required_target_or_arg() {
        assert!(is_usage_error(&anyhow::anyhow!("check requires a <TARGET>")));
        assert!(is_usage_error(&anyhow::anyhow!("replay requires <RUN_ID>")));
        assert!(is_usage_error(&anyhow::anyhow!(
            "triage requires at least one of --run-id, --log, or <TARGET>"
        )));
        assert!(!is_usage_error(&anyhow::anyhow!("worker failed with exit 1")));
    }

    #[test]
    fn sanitize_why_no_repro_human_line_removes_debug_wrappers_and_replaces_python_jdk() {
        use rewind_core::schema::RuntimeKind;

        assert_eq!(
            sanitize_why_no_repro_human_line(
                "status=passed, targetReached=Some(true), CPUs=Some(8)",
                RuntimeKind::Jvm
            ),
            "status=passed, targetReached=true, CPUs=8"
        );
        assert_eq!(
            sanitize_why_no_repro_human_line(
                "targetReached=Some(false), jdk=21",
                RuntimeKind::Jvm
            ),
            "targetReached=false, jdk=21"
        );
        assert_eq!(
            sanitize_why_no_repro_human_line(
                "targetReached=None, jdk=3.13.18, cpus=4",
                RuntimeKind::Python
            ),
            "targetReached=unknown, python=3.13.18, cpus=4"
        );
    }

    #[test]
    fn is_clean_pass_triage_and_format_triage_output_distinguish_clean_pass_from_failure() {
        use rewind_core::log_signatures::{LogSignatureMatch, SignatureCategory};
        use rewind_core::schema::RunStatus;
        use rewind_core::triage::{TriageCategory, TriageReport};

        let clean = TriageReport {
            category: TriageCategory::ConcurrencyOrTiming,
            target: "tests/test_a.py::test_ok".to_string(),
            summary: "Baseline passed; try concurrency sweep.".to_string(),
            runs_executed: 1,
            order_dependent: false,
            zero_steps: false,
            unmanaged_threads_observed: 0,
            unmanaged_thread_names: Vec::new(),
            isolated_status: Some(RunStatus::Pass),
            isolated_run_id: Some("pass0001".to_string()),
            failing_run_id: None,
            signatures: Vec::new(),
            recommended_verify_seeds: 50,
            diagnostics: Vec::new(),
            next_commands: vec![
                "rewind check --all-deterministic --seeds 50 -- tests/test_a.py::test_ok"
                    .to_string(),
            ],
        };
        assert!(is_clean_pass_triage(&clean));

        let human = format_triage_output(&clean, false).unwrap();
        assert!(human.contains("category=no_failure_observed"), "human:\n{human}");
        assert!(!human.contains("category=concurrency_or_timing"), "human:\n{human}");
        assert!(human.contains(CLEAN_PASS_TRIAGE_SUMMARY), "human:\n{human}");
        assert!(human.contains("next: rewind check"), "human:\n{human}");

        let json_str = format_triage_output(&clean, true).unwrap();
        let val: serde_json::Value = serde_json::from_str(&json_str).unwrap();
        assert_eq!(val["category"], "no_failure_observed");
        assert_eq!(val["summary"], CLEAN_PASS_TRIAGE_SUMMARY);
        assert_eq!(val["next"][0], clean.next_commands[0]);

        let real_fail = TriageReport {
            isolated_status: Some(RunStatus::Fail),
            failing_run_id: Some("fail0001".to_string()),
            signatures: vec![LogSignatureMatch {
                id: "sig".to_string(),
                category: SignatureCategory::Code,
                label: "Race".to_string(),
                matched_text: "AssertionError".to_string(),
                remediation: "check".to_string(),
                next_commands: Vec::new(),
                source: "stderr".to_string(),
            }],
            ..clean
        };
        assert!(!is_clean_pass_triage(&real_fail));

        let fail_human = format_triage_output(&real_fail, false).unwrap();
        assert!(
            fail_human.contains("category=concurrency_or_timing"),
            "fail_human:\n{fail_human}"
        );
        let fail_json: serde_json::Value =
            serde_json::from_str(&format_triage_output(&real_fail, true).unwrap()).unwrap();
        assert_eq!(fail_json["category"], "concurrency_or_timing");
    }

    #[test]
    fn rewrite_triage_next_commands_preserves_python_venv_and_store_flags() {
        use rewind_core::schema::RuntimeKind;

        let mut cmds = vec![
            "rewind check --all-deterministic --seeds 50 -- tests/test_a.py::test_x".to_string(),
            "rewind inspect why-no-repro --target tests/test_a.py::test_x".to_string(),
            "rewind bisect order -- tests/test_a.py::test_x tests/test_b.py::test_y".to_string(),
            "rewind inspect ls".to_string(),
        ];
        let py = rewindpy_cli::PythonCliExtra {
            venv: Some(std::path::PathBuf::from(".venv-base")),
            ..Default::default()
        };
        rewrite_triage_next_commands(
            &mut cmds,
            RuntimeKind::Python,
            &py,
            Some(std::path::Path::new("/tmp/s")),
        );

        assert_eq!(
            cmds[0],
            "rewind check --all-deterministic --seeds 50 --runtime python --venv .venv-base --store /tmp/s -- tests/test_a.py::test_x"
        );
        assert_eq!(
            cmds[1],
            "rewind inspect why-no-repro --target tests/test_a.py::test_x --store /tmp/s"
        );
        assert_eq!(
            cmds[2],
            "rewind bisect order --runtime python --venv .venv-base --store /tmp/s -- tests/test_a.py::test_x tests/test_b.py::test_y"
        );
        assert_eq!(cmds[3], "rewind inspect ls");

        for cmd in &cmds[..3] {
            assert!(
                parse_cli_from(split_shell_words_for_test(cmd)).is_ok(),
                "rewritten command failed to parse: {cmd}"
            );
        }
    }

    #[test]
    fn check_parses_gradle_arg_package_scope_and_jvm_arg() {
        let parsed = parse_cli_from([
            "rewind",
            "check",
            "--gradle-arg=-Pfoo=1",
            "--include-package",
            "com.x",
            "--exclude-package",
            "com.y",
            "--jvm-arg",
            "-Xmx1g",
            "--",
            "com.x.T#m",
        ])
        .unwrap();
        match parsed.command {
            RewindCommand::Check(c) => {
                assert_eq!(c.jvm.gradle_args, vec!["-Pfoo=1"]);
                assert_eq!(c.jvm.include_packages, vec!["com.x"]);
                assert_eq!(c.jvm.exclude_packages, vec!["com.y"]);
                assert_eq!(c.jvm.jvm_args, vec!["-Xmx1g"]);
                assert_eq!(c.check.target, vec!["com.x.T#m"]);
            }
            _ => panic!("expected check command"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn carbon_i18_i19_parse_cli_accepts_non_utf8_os_args_and_formats_json_parse_errors() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let non_utf8_store = OsString::from_vec(b"/tmp/rewind-store-\xff".to_vec());
        let parsed = parse_cli_from([
            OsString::from("rewind"),
            OsString::from("check"),
            OsString::from("--store"),
            non_utf8_store.clone(),
            OsString::from("--"),
            OsString::from("test_mod.py::test_fn"),
        ])
        .unwrap();
        match parsed.command {
            RewindCommand::Check(c) => {
                assert_eq!(c.check.store.unwrap().as_os_str(), non_utf8_store.as_os_str());
            }
            _ => panic!("expected check command"),
        }

        let err = parse_cli_from(["rewind", "check", "--json", "--not-a-real-flag"]).unwrap_err();
        assert_eq!(err.exit_code, 2);
        let rendered = format_cli_parse_error_json(&err).unwrap();
        let val: serde_json::Value = serde_json::from_str(&rendered).unwrap();
        assert_eq!(val["error"]["kind"], "usage_error");
        assert!(val["next"].as_array().unwrap().is_empty());
    }

    #[test]
    fn ab_rust_06_triage_cli_parses_and_forwards_order_seeds_zero_one_and_five() {
        for (raw, expected) in [("0", 0u64), ("1", 1u64), ("5", 5u64)] {
            let parsed = parse_cli_from([
                "rewind",
                "triage",
                "--order-seeds",
                raw,
                "--",
                "tests/test_suite.py",
            ])
            .unwrap();
            match parsed.command {
                RewindCommand::Triage(t) => {
                    assert!(t.command.is_none());
                    assert_eq!(t.triage.order_seeds, expected);
                    assert_eq!(t.triage.target, vec!["tests/test_suite.py"]);
                }
                _ => panic!("expected triage command"),
            }
        }
    }
}
