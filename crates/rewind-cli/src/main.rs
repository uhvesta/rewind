mod bisect_diff;
mod bisect_parallel;
mod build_cmds;
mod commands;
mod diff_minimize;
mod fault_spec_cmd;
mod pointers;
mod prove_cmds;
mod repro_cmd;
mod search_cmds;
mod skills;
mod snapshot_cmd;
mod toolchain_cmd;
mod triage_cmd;
mod wave3_cmds;

use bisect_diff::{
    handle_bisect_order, handle_diff_artifacts, BisectOrderArgs, DiffArtifactsArgs,
};
use bisect_parallel::{handle_bisect_parallel, BisectParallelArgs};
use build_cmds::{
    handle_audit_build_syscalls, handle_audit_classpath, handle_audit_relocatability,
    handle_bisect_change, handle_bisect_tasks, handle_check_history, handle_diff_build_inputs,
    handle_fuzz_inputs, handle_suggest_task_annotations, handle_verify_cache,
    handle_verify_inputs, handle_verify_normalizers, handle_why_failed, AuditBuildSyscallsArgs,
    AuditClasspathArgs, AuditRelocatabilityArgs, BisectChangeArgs, BisectTasksArgs,
    CheckHistoryArgs, DiffBuildInputsArgs, FuzzInputsArgs, SuggestTaskAnnotationsArgs,
    VerifyCacheArgs, VerifyInputsArgs, VerifyNormalizersArgs, WhyFailedArgs,
};
use clap::{Command, CommandFactory, FromArgMatches, Parser, Subcommand};
use commands::{
    handle_check_build, handle_check_unified, handle_diagnose, handle_events_unified,
    handle_fork_sweep_unified, handle_fork_unified, handle_jvm_namespace, handle_ls_unified,
    handle_py_namespace, handle_replay_unified, handle_where, handle_why_no_repro,
    CheckBuildArgs, DiagnoseArgs, JvmNamespaceArgs, PyNamespaceArgs, UnifiedCheckArgs,
    UnifiedForkArgs, UnifiedForkSweepArgs, UnifiedReplayArgs, WhereArgs, WhyNoReproArgs,
};
use diff_minimize::{handle_diff_runs, handle_minimize, DiffRunsArgs, MinimizeArgs};
use fault_spec_cmd::{handle_fault_spec, FaultSpecArgs};
use prove_cmds::{handle_prove, handle_prove_build, ProveArgs, ProveBuildArgs};
use repro_cmd::{handle_repro, ReproArgs};
use rewind_cli_common::cli::{AuditBytecodeArgs, EventsArgs, LsArgs, SliceCrashArgs};
use rewind_cli_common::commands::{handle_audit_bytecode, handle_slice_crash};
use search_cmds::{
    handle_audit_blindspots, handle_bisect_time, handle_cluster, handle_confirm,
    handle_queue_delay_sweep, handle_replay_fork, handle_scan, handle_sleep_sweep,
    handle_sweep_env, AuditBlindspotsArgs, BisectTimeArgs, ClusterArgs, ConfirmArgs,
    QueueDelaySweepArgs, ReplayForkArgs, ScanArgs, SleepSweepArgs, SweepEnvArgs,
};
use skills::{
    handle_install_gradle, handle_install_skills, handle_uninstall_skills, InstallGradleArgs,
    InstallSkillsArgs, UninstallSkillsArgs,
};
use snapshot_cmd::{handle_snapshot_doctor, SnapshotDoctorArgs};
use toolchain_cmd::{handle_jdk_fetch, JdkFetchArgs};
use triage_cmd::{handle_triage, TriageArgs};
use wave3_cmds::{
    handle_bazel_wrap, handle_classify_diff, handle_import_failure, handle_install_maven,
    handle_install_pytest, handle_unleash, handle_verify_config_cache, handle_verify_ic,
    BazelWrapArgs, ClassifyDiffArgs, ImportFailureArgs, InstallMavenArgs, InstallPytestArgs,
    UnleashArgs, VerifyConfigCacheArgs, VerifyIcArgs,
};

const TOP_LEVEL_HELP_TEMPLATE: &str = "\
{about-with-newline}
{usage-heading} {usage}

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
Commands by Workflow:

Triage & Diagnosis:
  diagnose                  Triage failed Gradle builds, logs, or JUnit XMLs (`[infra]` vs `[code]`)
  repro                     Reproduce, triage, prove, and localize a `capsule-v1.json` failure
  triage                    Classify a flaky test, run ID, or log into an actionable root-cause bucket
  why-no-repro              Diagnose why a flaky bug did not reproduce across 7 control-plane checks
  scan                      Statically scan Java, Kotlin, and Python files for flakiness smells
  unleash                   Hunt a compiled JVM test suite for flaky tests and print verified repro commands
  import-failure            Synthesize `capsule-v2.bin`, `ExpectedSignature`, & `FaultSpecV1` from CI logs/JUnit XML
  classify-diff             DeFlaker diff impact classifier (`likely_regression` vs `pre_existing_flake`)
  slice-crash               Slice JVM crash stack traces against bytecode for surgical breakpoints

Schedule Search, Replay & Inspection:
  check                     Search deterministic schedules/perturbations to reproduce & localize a bug
  where                     Reconstruct thread, lock, connection, and async-chain state at a step
  events                    Query canonical execution events recorded for a run
  replay                    Deterministically replay a recorded run and verify SHA-256 `eventHash` parity
  fork                      Replay through `<STEP>`, then branch onto a new schedule from `<STEP> + 1`
  fork-sweep                Sweep counterfactual fork points across `[from, to]` for suffix failures
  ls                        List recorded runs across Rewind run stores
  jvm                       Explicit JVM runtime namespace (`rewind jvm <subcommand>`)
  py                        Explicit Python runtime namespace (`rewind py <subcommand>`)

Targeted Sweeps, Faults & Clustering:
  confirm                   Actively confirm or refute candidate data races and lock cycles from a run
  sleep-sweep               Sweep recorded sleep and timed-wait sites under `0x`, `2x`, and `never`
  bisect-time               Binary-search virtual-clock epochs (or `--queue-delay` dispatch delays)
  sweep-queue-delay         Binary-search artificial executor/queue delays `[min_ms, max_ms]`
  sweep-env                 Sweep manifest-guided `TZ`, `LC_ALL`, virtual CPUs, `HOME`/`PATH`, & `listdir`
  fault-spec                Extract deterministic `rewind-fault-spec/v1` network/RPC fault rules
  replay-fork               Reconstruct CI single-fork JVM test order from JUnit `TEST-*.xml` reports
  cluster                   Cluster failing runs by normalized stack signature and rank causal orderings
  audit-blindspots          Diff recorded manifest vs OS syscalls to find native/JNI file-open blind spots

Bisection, Minimization & Diffs:
  bisect-order              Delta-debug test-order pollution into a minimal `(polluter, victim)` pair
  bisect-parallel           Delta-debug parallel test collisions into a minimal colliding subset
  minimize                  Delta-debug a failing schedule into minimal required context switches
  diff-runs                 Diff two recorded runs side-by-side to pinpoint first canonical divergence
  diff-artifacts            Compare ZIP/JAR/WHL archives, files, or directories for nondeterminism

Counterfactual Causal Proofs:
  prove                     Construct or re-verify (`--verify`) a 1-step counterfactual `rewind-proof/v1`
  prove-build               Prove the minimal adjacent Gradle task swap causing build divergence

Gradle Build Order, Classpath, Hermeticity & History:
  check-build               Detect order-dependent Gradle task failures and nondeterministic outputs
  why-failed                Reconstruct causal Gradle task chain, missing producers, and log causes
  audit-classpath           Audit JVM classpath entries for shadowed classes and ABI linkage mismatches
  audit-bytecode            Statically audit JVM bytecode (`.class`/JARs) for concurrency & Gradle hazards
  bisect-tasks              Delta-debug failing vs passing Gradle task orders into a conflicting pair
  verify-cache              Verify Gradle build-cache relocatability across distinct workspace directories
  verify-config-cache       2-run (cold -> warm) Gradle Configuration Cache proof & remediation parser
  verify-ic                 2-run incremental vs clean (`--rerun-tasks`) `.class` ABI & bytecode verifier
  verify-inputs             Enforce a Gradle task's declared inputs inside an isolated allowlist sandbox
  verify-normalizers        Test Gradle task sensitivity to no-op input formatting changes
  fuzz-inputs               Fuzz task inputs with seeded perturbations to expose stale caches/diffs
  audit-relocatability      Audit Gradle build outputs for embedded absolute paths and host metadata
  diff-build-inputs         Diff Gradle task cache fingerprints between baseline and current builds
  suggest-task-annotations  Emit Kotlin & Groovy task annotation and ordering fixes from reports
  bisect-change             Binary-search git history `[good..bad]` using clean `git archive` snapshots
  check-history             Walk recent git commits comparing incremental vs clean Gradle build parity
  audit-build-syscalls      Audit build filesystem syscalls against declared task inputs and outputs

Snapshots, Toolchains & Installers:
  snapshot-doctor           Probe host CoW FS, CRIU, open-source VM runtimes, and cached Linux JDKs
  jdk-fetch                 Fetch or list cached hermetic GPLv2+CE OpenJDK toolchains
  bazel-wrap                Bazel `--run_under` wrapper with zero-pollution `rewind-bazel-capsule.json` capture
  install-gradle            Extract Gradle plugin JARs and manage always-on `init.d` profiling
  install-maven             Install/inspect/remove always-on Maven profiling in `.mvn/extensions.xml` & `jvm.config`
  install-pytest            Install/inspect/remove always-on failure-only pytest hook in `conftest.py`
  install-skills            Interactive terminal-only plugin & skill installer (alias: `install-plugin`)
  uninstall-plugin          Interactive terminal-only plugin uninstaller (alias: `uninstall-skills`)
  help                      Print help for a subcommand (`rewind help <command>`)

Quick Start (see `rewind <command> --help` for flags, mechanics, and examples):
  rewind diagnose --dir . --log build.log
  rewind triage -- tests/test_counter.py::test_counter_buggy
  rewind check -- tests/test_counter.py::test_counter_buggy";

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

#[derive(Debug, Subcommand)]
enum RewindCommand {
    /// Triage failed Gradle builds, console logs, or JUnit XML results into next commands.
    #[command(
        long_about = "\
Intent & Outcome:
  Triage failed Gradle builds, build console logs (`--log`), or JUnit XML test
  suites into deduplicated failures, `[infra]` vs `[code]` classifications, and
  actionable `next:` commands.

How It Works:
  Performs Layer 0 passive analysis by reading `build/reports/rewind/failure-report.json`,
  scanning `**/build/test-results/**/TEST-*.xml`, and optionally parsing `--log <PATH>`
  against known Gradle/JVM infrastructure and code failure signatures without
  re-running tasks.",
        after_help = "\
Examples:
  rewind diagnose
  rewind diagnose --dir examples/jvm-gradle-project --log build.log
  rewind diagnose --report build/reports/rewind/failure-report.json --max-stack-frames 25 --json

See Also:
  rewind repro --help        Reproduce & localize from a captured capsule
  rewind check-build --help  Shuffle Gradle tasks for order or cache flakiness
  rewind why-failed --help   Diagnose failures across build, test, and run stores"
    )]
    Diagnose(DiagnoseArgs),

    /// Reproduce, triage, prove, and localize failures from a `capsule-v1.json`, Bazel, or imported `capsule-v2.bin` capsule.
    #[command(
        long_about = "\
Intent & Outcome:
  Reproduce a failed Gradle build or test from a captured `capsule-v1.json`
  (`rewind-capsule/v1`), separating `[PROVEN]` from `[candidate]` culprit
  source ranges (`rewind-proof/v1`) with `next:` pointers.

How It Works:
  Loads `<CAPSULE_PATH>` (or discovers the newest capsule under `--dir` with `--last`),
  verifies OS/JDK/CPU/classpath parity, classifies infra signatures, reruns the
  exact JVM launch uninstrumented, probes order sensitivity, runs `SyncSketchV1`-guided
  schedule search up to `--seeds`, and drives counterfactual causal proof.

Imported capsule-v2.bin (`rewind import-failure`):
  It records only the failure (test id, exception, frames), no launch. For a JVM test
  (`pkg.Class#method`, from the capsule or `--target`) the launch is built locally from
  `--cp` or the classpath `rewind check` would resolve under `--dir`, plus the local JDK,
  and the pipeline above runs with the imported failure as expected signature. Unknown
  target, pytest node id, or unresolvable classpath: a diagnosis-only `inconclusive`
  report (`diagnosis_only: ...`) saying what is missing, with runnable `next` commands.

Capsule Trust:
  A capsule is data, not an execution plan: the JDK is resolved locally (a capsule-named
  java is used only when it is a JDK under a trusted local JDK location), the working dir
  and classpath must lie inside `--dir`, a `--trust-root`, or the Gradle/Maven caches
  (foreign CI paths are rebased, missing ones dropped), JVM args pass an allowlist, and
  test selectors starting with `-` are refused. Every decision is listed in the
  `capsule_trust` stage and the JSON `trust` object. Widen with `--trust-root`,
  `--allow-jvm-arg`, `--java-home`, or `--trust-capsule` (verbatim launch, with a warning).

Exit Codes:
  0  Report produced (see `verdict`).
  2  Launch blocked by the capsule trust policy; nothing was executed (`trust.blocked`).",
        after_help = "\
Examples:
  rewind repro --last
  rewind repro build/reports/rewind/capsule-v1.json --seeds 200 --json
  rewind repro --last --dir examples/jvm-gradle-project --jobs 2
  rewind repro capsule-v2.bin --dir . --target com.acme.FooTest#bar --seeds 50

See Also:
  rewind diagnose --help      Passive failure analysis of Gradle reports/logs
  rewind prove --help         Counterfactual causal proof of a failing run
  rewind why-no-repro --help  Explain why a flaky bug did not reproduce locally"
    )]
    Repro(ReproArgs),

    /// Classify a flaky/failing test, run ID, or log into an actionable root-cause bucket.
    #[command(
        long_about = "\
Intent & Outcome:
  Classify why a test or run failed (`order_dependency`, `infrastructure`,
  `environment_failure`, `harness_error`, `outside_managed_boundary`,
  `statistical_hypothesis`, `concurrency_or_timing`, or `deterministic_failure`)
  and emit concrete `next:` commands before investing schedule seeds.

How It Works:
  Inspects an existing stored run (`--run-id`), parses an offline build/test log
  (`--log`), or executes bounded live probes (isolated baseline, optional `--suite`
  comparison, and `--order-seeds`) while checking harness health, managed boundary
  coverage (`steps == 0` / `unmanaged_threads_observed`), and entropy/log signals.",
        after_help = "\
Examples:
  rewind triage -- tests/test_counter.py::test_counter_buggy
  rewind triage --suite tests/test_suite.py -- tests/test_suite.py::test_victim
  rewind triage --run-id a1b2c3d4 --json
  rewind triage --log build.log --json

See Also:
  rewind check --help         Deterministic schedule search across seeds
  rewind why-no-repro --help  7-diagnostic control-plane analysis on no-repro
  rewind bisect-order --help  Delta-debug test-order pollution into a pair"
    )]
    Triage(TriageArgs),

    /// Search deterministic schedules (`pct`/`pct-sync`/`wakeup`/`conflict`/`surgical`/`starve`/`exhaustive`/`guided`/`random`/`all`) and localize decidingStep.
    #[command(
        long_about = "\
Intent & Outcome:
  Search deterministic thread schedules to reproduce intermittent concurrency,
  timing, classpath, or boundary bugs, clustering failures (`clustering`) and
  reporting failing `run_id`s, `decidingStep` (or `decidingRange`), and `next:`
  pointers.

How It Works:
  Runs threads under Rewind's single-token cooperative scheduler (`--strategy`)
  across `--seeds` with optional zero-false-positive detectors, chaos perturbations,
  virtual clocks, and boundary/snapshot controls (`--unmanaged`, `--port-isolation`,
  `--fault-spec`, `--queue-delay-max-ms`, `--snapshot-mode`). Automatically
  clusters failures and correlates ordering predicates.",
        after_help = "\
Examples:
  rewind check --strategy all --seeds 50 -- tests/test_counter.py::test_counter_buggy
  rewind check --strategy exhaustive --max-preemptions 2 -- tests/test_counter.py::test_counter_buggy
  rewind check --strategy guided --seeds 40 -- tests/test_counter.py::test_counter_buggy
  rewind check --runtime jvm --cp build/classes/java/test --junit --all-deterministic --shuffle-classpath --seeds 50 -- com.example.MyTest#myTest

See Also:
  rewind where --help         Inspect thread/lock state at decidingStep
  rewind prove --help         Counterfactual proof & culprit source-range ranking
  rewind why-no-repro --help  Diagnose runs that pass or miss managed boundaries"
    )]
    Check(UnifiedCheckArgs),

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
  rewind where a1b2c3d4
  rewind where a1b2c3d4 --step 14 --context-window 8
  rewind where a1b2c3d4 --step 14 --json

See Also:
  rewind events --help     Query filtered execution events in a step window
  rewind fork --help       Branch a counterfactual schedule from <STEP> + 1
  rewind diff-runs --help  Diff two runs to pinpoint first divergence"
    )]
    Where(WhereArgs),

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
  rewind why-no-repro
  rewind why-no-repro a1b2c3d4 --capsule ci-capsule.json --json
  rewind why-no-repro --target tests/test_app.py::test_fn

See Also:
  rewind triage --help            Classify root cause before spending seeds
  rewind audit-blindspots --help  Static scan for unmanaged threads/I/O/wall clocks
  rewind check --help             Explore schedules with unmanaged/fault/delay options"
    )]
    WhyNoRepro(WhyNoReproArgs),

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
  rewind events a1b2c3d4 --from 10 --to 30
  rewind events a1b2c3d4 --tid T1 --kind SYNC_BLOCK
  rewind events a1b2c3d4 --kind MEM_WRITE --json

See Also:
  rewind where --help      Reconstruct thread/lock state at a specific step
  rewind diff-runs --help  Compare events between passing and failing runs
  rewind ls --help         List recorded runs and statuses"
    )]
    Events(EventsArgs),

    /// Deterministically replay a recorded run and verify exact SHA-256 eventHash parity.
    #[command(
        long_about = "\
Intent & Outcome:
  Deterministically re-execute a recorded run and verify SHA-256 `eventHash`
  parity (`identical=true` or `divergence` diagnostics), surfacing leaked wall
  clocks, unmanaged I/O, or external state.

How It Works:
  Replays the recorded decisions in `schedule.bin` under the same cooperative
  runtime configuration, computes the canonical `events.jsonl` SHA-256 hash, and
  compares it step-by-step against the parent run.",
        after_help = "\
Examples:
  rewind replay a1b2c3d4
  rewind replay a1b2c3d4 --json
  rewind replay a1b2c3d4 --runtime jvm --cp build/classes/java/test

See Also:
  rewind diff-runs --help  Pinpoint first divergence between two runs
  rewind fork --help       Branch a new schedule after a deterministic prefix
  rewind where --help      Inspect thread/lock state at a failure or divergence step"
    )]
    Replay(UnifiedReplayArgs),

    /// Replay through `<STEP>`, then explore a new schedule (`pct`/`pct-sync`/`wakeup`/`conflict`/`starve`/`random`) from `<STEP> + 1`.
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
  rewind fork a1b2c3d4 14 --seed 1
  rewind fork a1b2c3d4 --from 14 --seed 2 --strategy pct-sync
  rewind fork a1b2c3d4 14 --seed 0 --json

See Also:
  rewind fork-sweep --help  Sweep fork steps across `[--from, --to]`
  rewind prove --help       Automate counterfactual proof and source-range ranking
  rewind where --help       Choose a `<STEP>` from thread/lock state"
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
  Iterates steps from `--from` to `--to` by `--stride` (optionally in parallel via
  `--jobs` and accelerated via `--snapshot-mode`), replaying each prefix and
  exploring `--seeds` suffix schedules per step.",
        after_help = "\
Examples:
  rewind fork-sweep a1b2c3d4 --from 10 --to 30
  rewind fork-sweep a1b2c3d4 --from 10 --to 30 --stride 2 --seeds 3 --strategy pct-sync --keep-going
  rewind fork-sweep a1b2c3d4 --from 0 --to 50 --jobs 2 --json

See Also:
  rewind fork --help      Single-step counterfactual fork from `<STEP> + 1`
  rewind minimize --help  Shrink a failing schedule to minimal context switches
  rewind where --help     Inspect thread/lock state around `<STEP>`"
    )]
    ForkSweep(UnifiedForkSweepArgs),

    /// Run Level 2 Gradle task-order shuffling and pinpoint conflicting task pairs.
    #[command(
        long_about = "\
Intent & Outcome:
  Detect order-dependent Gradle task failures and nondeterministic build outputs
  across shuffled task graphs, reporting `conflicting_task_pairs`, `output_variants`,
  and `next:` pointers.

How It Works:
  Executes `./gradlew` across `--seeds` cycle-free `mustRunAfter` permutations
  (preserving `dependsOn` edges with `--rerun-tasks --no-build-cache`, optionally
  isolated via `--vm` or `--snapshot-mode`) and SHA-256-hashes `--output-file`
  targets to correlate conflicts with earlier/later task pairs.",
        after_help = "\
Examples:
  rewind check-build --dir examples/jvm-gradle-project --seeds 10 -- :sub-a:gen :sub-b:use
  rewind check-build --seeds 10 --output-file build/libs/app.jar --stop-on-conflict -- assemble
  rewind check-build --dir . --seeds 10 --json -- check

See Also:
  rewind bisect-tasks --help    Delta-debug conflicting pairs to minimal edge set
  rewind prove-build --help     Synthesize & verify a minimal `mustRunAfter` fix
  rewind diff-artifacts --help  Explain byte-level differences between build outputs"
    )]
    CheckBuild(CheckBuildArgs),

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
  rewind bisect-order -- test_a test_b test_c
  rewind bisect-order --test-order-seed 42 --max-runs 50 -- tests/test_suite.py::test_1 tests/test_suite.py::test_2
  rewind bisect-order --runtime jvm --junit --victim com.example.T#victim -- com.example.T#p1 com.example.T#victim

See Also:
  rewind triage --help           Confirm `order_dependency` before bisecting
  rewind check --help            Reproduce under shuffled test ordering (`--test-order-seed`)
  rewind bisect-parallel --help  Delta-debug parallel test collisions"
    )]
    BisectOrder(BisectOrderArgs),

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
  rewind bisect-parallel --jobs 2 -- test_a test_b test_c
  rewind bisect-parallel --jobs 2 --max-runs 80 -- tests/test_a.py::test_1 tests/test_b.py::test_2
  rewind bisect-parallel --runtime jvm --junit --jobs 2 -- com.example.A#t1 com.example.B#t2

See Also:
  rewind bisect-order --help  Delta-debug sequential test-order pollution
  rewind check --help         Isolate port/race issues with `--port-isolation` or `--detect-port-leaks`"
    )]
    BisectParallel(BisectParallelArgs),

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
  rewind minimize a1b2c3d4
  rewind minimize a1b2c3d4 --max-runs 100 --json
  rewind minimize a1b2c3d4 --runtime jvm --cp build/classes/java/test

See Also:
  rewind prove --help      Prove & rank the minimal causal `decidingRange`
  rewind where --help      Inspect state at each minimal switch point
  rewind diff-runs --help  Compare minimized run against a passing sibling"
    )]
    Minimize(MinimizeArgs),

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
  rewind diff-runs a1b2c3d4 e5f67890
  rewind diff-runs a1b2c3d4 e5f67890 --context 10 --json
  rewind diff-runs a1b2c3d4 e5f67890 --store .rewind/runs

See Also:
  rewind where --help   Inspect full thread/lock state at the divergence step
  rewind events --help  Filter raw canonical events around the divergence step
  rewind replay --help  Verify replay parity on a single run"
    )]
    DiffRuns(DiffRunsArgs),

    /// Compare two build artifacts (ZIP/JAR/WHL archives, files, or directories) deterministically.
    #[command(
        long_about = "\
Intent & Outcome:
  Compare two build artifacts (ZIP/JAR/WHL archives, regular files, or directories)
  to classify non-reproducible diffs (`entry_order`, `timestamp`, `permissions`,
  `embedded_absolute_path`, `embedded_hostname_or_user`, `reordered_lines`,
  `lambda_numbering`, `content_diff`), attribute writers via `--writers`, and emit
  remediations. `kind: identical` (exit 0) only when the bytes are identical;
  archives with identical entries but different bytes report the container-level
  cause (detail `archive_container: ...` for archive comment, header flags, extra
  fields or compression stream, else `unexplained_byte_difference: ...`) and
  exit 1 like any other difference.

How It Works:
  Parses ZIP/JAR/WHL central directories and inflates entries in pure Rust (or
  walks files/directories), comparing order, timestamps, permissions, digests, and
  content patterns up to `--max-entries`, optionally joining `--writers` manifests.",
        after_help = "\
Examples:
  rewind diff-artifacts build/libs/a.jar build/libs/b.jar
  rewind diff-artifacts dist/a.jar dist/b.jar --writers build/reports/rewind/task-io-manifest.json
  rewind diff-artifacts dist/run1 dist/run2 --max-entries 100 --json

See Also:
  rewind check-build --help            Generate artifacts across shuffled task orders
  rewind verify-normalizers --help     Verify Gradle archive normalization settings
  rewind audit-relocatability --help   Audit tasks for path/timestamp/locale leaks"
    )]
    DiffArtifacts(DiffArtifactsArgs),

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
  rewind ls
  rewind ls --status fail --limit 20
  rewind ls --target CounterTest --json

See Also:
  rewind where --help    Inspect a listed `run_id` at its failure step
  rewind replay --help   Verify deterministic replay of a listed `run_id`
  rewind cluster --help  Cluster multiple failed runs by signature and predicates"
    )]
    Ls(LsArgs),

    /// Explicit JVM runtime commands (`rewind jvm check`, `rewind jvm replay`, ...).
    #[command(
        long_about = "\
Intent & Outcome:
  Run Rewind runtime subcommands (`check`, `replay`, `fork`, `fork-sweep`,
  `where`, `events`, `ls`) explicitly against the JVM backend when target
  inference is ambiguous or JVM flags (`--cp`, `--junit`, `--agent-jar`,
  `--jvm-arg`, `--jdk-vendor`, `--jdk-version`) are needed.

How It Works:
  Selects `JvmBackend` directly and attaches the ASM bytecode agent (`rewind-agent-all.jar`)
  to intercept monitors, `java.util.concurrent` locks/atomics, virtual time, PRNGs,
  and threads under Rewind's cooperative scheduler.",
        after_help = "\
Examples:
  rewind jvm check --cp build/classes/java/test --junit --seeds 50 -- com.example.MyTest#myTest
  rewind jvm replay a1b2c3d4
  rewind jvm where a1b2c3d4 --step 14

See Also:
  rewind check --help          Unified schedule search (auto-detects JVM or Python)
  rewind jdk-fetch --help      Fetch/cache a hermetic Temurin/Zulu/Corretto JDK
  rewind install-gradle --help Install embedded agent/Gradle JARs into `~/.rewind`"
    )]
    Jvm(JvmNamespaceArgs),

    /// Explicit Python runtime commands (`rewind py check`, `rewind py replay`, ...).
    #[command(
        long_about = "\
Intent & Outcome:
  Run Rewind runtime subcommands (`check`, `replay`, `fork`, `fork-sweep`,
  `where`, `events`, `ls`) explicitly against Python when target inference is
  ambiguous or Python flags (`--python`, `--venv`, `--runner`, `--preempt-on`) are
  needed.

How It Works:
  Selects `PythonBackend` directly and instruments `threading`, `asyncio`/futures,
  `time.sleep`/clocks, and `random`/`os.urandom` via `shared-op`, `line`, or
  `instruction` preemption hooks under Rewind's cooperative scheduler.",
        after_help = "\
Examples:
  rewind py check --seeds 50 -- tests/test_counter.py::test_buggy
  rewind py check --venv .venv --preempt-on instruction --seeds 50 -- tests/test_race.py
  rewind py replay a1b2c3d4

See Also:
  rewind check --help             Unified schedule search (auto-detects Python or JVM)
  rewind audit-blindspots --help  Check Python code for raw OS threads or C-level waits"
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
  and init scripts for `--target`.",
        after_help = "\
Examples (must be run interactively in a human terminal):
  rewind install-skills
  rewind install-plugin --target claude --without-gradle
  rewind install-plugin --target all --with-gradle

See Also:
  rewind uninstall-plugin --help  Remove installed Rewind agent plugin bundles
  rewind install-gradle --help    Extract Gradle JARs and configure `--always-on` without skills"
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
  rewind uninstall-plugin --target all

See Also:
  rewind install-skills --help  Install skills, MCP configs, and optional Gradle JARs"
    )]
    UninstallPlugin(UninstallSkillsArgs),

    /// Extract embedded Gradle plugin JARs and init scripts into `~/.rewind` (or `--dir`).
    #[command(
        long_about = "\
Intent & Outcome:
  Extract Rewind's embedded Gradle plugin JARs and init scripts into `~/.rewind`
  (or `--dir`) and optionally enable or remove the always-on failure-capsule
  profiler under `<GRADLE_USER_HOME>/init.d/`.

How It Works:
  Exactly one operation per invocation (`--always-on`, `--uninstall` and `--status`
  are mutually exclusive). With no operation flag, unpacks embedded JARs and
  `.gradle.kts` init scripts into `<dir>/lib/` and `<dir>/gradle/`. `--always-on`
  also configures `<gradle-user-home>/init.d/rewind-profile-init.gradle.kts` at
  `--profile-tier` (`tier0`, `tier1`, `tier2`); `--uninstall` removes only Rewind's
  `init.d` script; `--status` reads both locations without writing (installed, tier,
  plugin jar, and whether the script and artifacts match this binary) and exits 0.
  `--json` works with every operation and includes `next` pointers.",
        after_help = "\
Examples:
  rewind install-gradle
  rewind install-gradle --always-on --profile-tier tier1
  rewind install-gradle --status --json
  rewind install-gradle --uninstall
  rewind install-gradle --dir /tmp/rw --gradle-user-home /tmp/gh --status
  ./gradlew rewindCheck -I ~/.rewind/gradle/rewind-init.gradle.kts

See Also:
  rewind repro --help        Reproduce and localize failures from captured capsules
  rewind diagnose --help     Passive analysis of `failure-report.json` / logs
  rewind check-build --help  Shuffle Gradle task graphs for ordering/cache bugs"
    )]
    InstallGradle(InstallGradleArgs),

    /// Actively confirm or refute candidate races and lock cycles extracted from a run.
    #[command(
        long_about = "\
Intent & Outcome:
  Actively confirm or refute candidate data races and lock-order inversions in a
  recorded run, separating true bugs (`confirmed`) from benign patterns (`benign`)
  with failing `run_id`s and `next:` pointers.

How It Works:
  Inspects `events.jsonl` for conflicting `MEM_READ`/`MEM_WRITE` accesses and
  lock-order cycles, then runs targeted schedule forks at each candidate's step
  for up to `--attempts` probes across `(A before B)` and `(B before A)` orderings.",
        after_help = "\
Examples:
  rewind confirm a1b2c3d4
  rewind confirm a1b2c3d4 --attempts 20 --json
  rewind confirm a1b2c3d4 --runtime jvm --cp build/classes/java/test

See Also:
  rewind check --help   Run full schedule search with `--detect-races` / `--detect-lock-cycles`
  rewind where --help   Inspect thread/lock state at a confirmed race step
  rewind prove --help   Generate a 1-step counterfactual proof artifact"
    )]
    Confirm(ConfirmArgs),

    /// Discover sleep/timed-wait sites and fork schedules under 0x, 2x, and never scaling.
    #[command(
        long_about = "\
Intent & Outcome:
  Identify tests whose pass/fail outcome depends on `Thread.sleep`, `time.sleep`,
  or timed-wait durations, reporting `flipping_sites`, failing `run_id`s, and
  `next:` pointers.

How It Works:
  Records a baseline run, extracts sleep/timed-wait sites from `events.jsonl`, and
  forks each site under `0x` (zero sleep), `2x` (doubled virtual delay), and
  `never` (`--timeout-chaos`) scaling. On the JVM, each plain `Thread.sleep` site
  also gets a `starve` probe: full runs over seeds 0-3 in which the first sleep at
  the site, taken while another thread is runnable, gives that thread no progress
  (virtual time still advances by the sleep). A failure there means the test uses
  the sleep as synchronization; it is marked `timing_margin` with the sleep
  duration as the margin. Probe runs record their scaling in `run.json`
  (`perturbations.sleepScaleFactor` / `sleepScaleSite`), so `rewind replay`
  reproduces them.",
        after_help = "\
Examples:
  rewind sleep-sweep -- tests/test_timing.py::test_wait
  rewind sleep-sweep --runtime jvm --cp build/classes/java/test --junit -- com.example.SleepTest#flaky
  rewind sleep-sweep --json -- tests/test_timing.py::test_wait

See Also:
  rewind sweep-queue-delay --help  Binary-search async executor queue-delay thresholds
  rewind bisect-time --help        Binary-search wall-clock epochs for date/expiry bugs
  rewind check --help              Run schedule search with `--timeout-chaos` or `--clock-chaos`"
    )]
    SleepSweep(SleepSweepArgs),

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
  rewind bisect-time --from-epoch 2024-01-01 --to-epoch 2030-01-01 -- tests/test_cert.py::test_expiry
  rewind bisect-time --probe-presets --json -- com.example.ClockTest#testMidnight
  rewind bisect-time --queue-delay --queue-delay-max-ms 2000 -- com.example.AsyncTest#race

See Also:
  rewind sweep-queue-delay --help  Dedicated queue-delay threshold binary search
  rewind sleep-sweep --help        Sweep 0x/2x/never scaling on sleep/timed-wait sites
  rewind sweep-env --help          Sweep TZ/locale/CPU environment factors"
    )]
    BisectTime(BisectTimeArgs),

    /// Binary-search artificial executor/queue dispatch delays `[min_ms, max_ms]` to expose async timing races.
    #[command(
        visible_alias = "queue-delay-sweep",
        long_about = "\
Intent & Outcome:
  Pinpoint the smallest artificial executor/queue dispatch delay threshold in
  milliseconds where an async/callback test flips between passing and failing,
  retaining the failing run and emitting `next:` pointers.

How It Works:
  Probes `[--queue-delay-min-ms, --queue-delay-max-ms]` via
  `REWIND_QUEUE_DELAY_MAX_MS` and binary-searches the pass/fail threshold down to
  `--tolerance-ms`, pruning passing intermediate runs.",
        after_help = "\
Examples:
  rewind sweep-queue-delay -- tests/test_async.py::test_race
  rewind sweep-queue-delay --queue-delay-min-ms 0 --queue-delay-max-ms 2000 --json -- com.example.AsyncTest#race
  rewind queue-delay-sweep --tolerance-ms 5 -- com.example.AsyncTest#race

See Also:
  rewind check --help        Reproduce async races with `--queue-delay-max-ms` / `--executor-descriptors`
  rewind sleep-sweep --help  Sweep 0x/2x/never scaling on explicit sleep sites
  rewind where --help        Inspect failing async run state"
    )]
    SweepQueueDelay(QueueDelaySweepArgs),

    /// Extract deterministic `rewind-fault-spec/v1` network/RPC fault rules from traces or capsules.
    #[command(
        long_about = "\
Intent & Outcome:
  Convert raw stack traces/logs (`--from-trace`) or Gradle failure capsules
  (`--from-capsule`) into deterministic `rewind-fault-spec/v1` (`http`, `grpc`,
  `socket`) fault rules ready for `rewind check --fault-spec`.

How It Works:
  Parses exception chains, HTTP/gRPC status codes, stream resets, timeouts, and
  URL/authority/method targets from `--from-trace` (or stdin `-`) and/or
  `--from-capsule`, deduplicates rules, and optionally writes `--out`.",
        after_help = "\
Examples:
  rewind fault-spec --from-trace failure.log --out fault-spec.json
  rewind fault-spec --from-capsule build/reports/rewind/capsule-v1.json --json
  cat failure.log | rewind fault-spec --from-trace -

See Also:
  rewind check --help   Inject generated rules via `--fault-spec <PATH>`
  rewind repro --help   Reproduce a failure from `capsule-v1.json`"
    )]
    FaultSpec(FaultSpecArgs),

    /// Sweep environment factors (`TZ`, `LC_ALL`, virtual CPUs, empty HOME/PATH, listdir order).
    #[command(
        long_about = "\
Intent & Outcome:
  Uncover environment-dependent test flakiness (timezone, locale folding, CPU
  count, missing `HOME`/`PATH`, or filesystem `listdir` ordering) and report
  flipping factors with `next:` pointers.

How It Works:
  Inspects a baseline `manifest.json` (or `--manifest`) to prioritize relevant
  environment factors (or sweeps all with `--all-factors`), re-running with
  isolated overrides and retaining flipping runs.",
        after_help = "\
Examples:
  rewind sweep-env -- tests/test_locale.py::test_upper
  rewind sweep-env --all-factors --json -- tests/test_env.py::test_tz
  rewind sweep-env --manifest .rewind-rt/runs/a1b2c3d4/manifest.json -- com.example.EnvTest

See Also:
  rewind bisect-time --help  Search virtual UTC epoch boundaries (`midnight`/`dst`/`y2038`)
  rewind prove --help        Generate `PROVEN_INPUT_CAUSAL` proof (`--mode env`)"
    )]
    SweepEnv(SweepEnvArgs),

    /// Reconstruct CI single-fork JVM test execution order from JUnit `TEST-*.xml` timestamps.
    #[command(
        long_about = "\
Intent & Outcome:
  Reproduce CI single-worker JVM test-order pollution from JUnit `TEST-*.xml`
  reports, printing the reconstructed class sequence (`--dry-run`) or executing
  it under Rewind (`rewind bisect-order` ready).

How It Works:
  Parses timestamps, durations, and `hostname` attributes inside
  `--junit-xml-dir`, selects the worker host (preferring `--hostname` or the
  host with failures), sorts classes chronologically, and optionally runs a single
  JVM fork.",
        after_help = "\
Examples:
  rewind replay-fork --junit-xml-dir build/test-results/test --dry-run
  rewind replay-fork --junit-xml-dir build/test-results/test --dry-run --json
  rewind replay-fork --junit-xml-dir build/test-results/test --hostname ci-node-2 --cp build/classes/java/test

See Also:
  rewind bisect-order --help  Delta-debug the reconstructed order to `(polluter, victim)`
  rewind triage --help        Verify order dependency on a failing test"
    )]
    ReplayFork(ReplayForkArgs),

    /// Cluster failing runs by normalized stack signature and score causal ordering predicates.
    #[command(
        long_about = "\
Intent & Outcome:
  Group failing runs into distinct bug clusters by exception type, normalized stack
  frames, and deciding location, while ranking event-site orderings
  `(site_a before site_b)` most correlated with failure.

How It Works:
  Scans Rewind run stores (`--store`, `--target`, `--run-id`, `--limit`), strips
  addresses and line noise to bucket failures, and scores conditional failure
  deltas `P(fail | A<B) - P(fail | B<A)` across event traces.",
        after_help = "\
Examples:
  rewind cluster
  rewind cluster --target CounterTest --limit 200 --json
  rewind cluster --run-id fail_a --run-id fail_b --run-id pass_a

See Also:
  rewind ls --help     List raw run statuses before clustering
  rewind where --help  Inspect thread/lock state for a cluster's representative `run_id`"
    )]
    Cluster(ClusterArgs),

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
  `--collection-shuffle`, `--test-order-seed 1`, or `rewind sleep-sweep`.",
        after_help = "\
Examples:
  rewind scan
  rewind scan --dir src/test --limit 25
  rewind scan --dir . --include-low
  rewind scan --dir . --json

See Also:
  rewind check --help             Actively verify candidate targets under Rewind
  rewind audit-blindspots --help  Check for native/JNI/syscall gaps beyond static smells"
    )]
    Scan(ScanArgs),

    /// Diff recorded input manifest against OS-level syscall opens to find native/JNI blind spots.
    #[command(
        long_about = "\
Intent & Outcome:
  Detect files opened by native code, JNI libraries, or subprocesses outside
  Rewind's JVM/Python hooks (`unobserved_native_opens`), reporting manifest
  coverage and `next:` pointers.

How It Works:
  Diffs a recorded `manifest.json` against an offline `--syscall-log` (`strace`,
  `dtruss`, `fs_usage`, or path list) or a live traced run of `<TARGET>`, filtering
  system runtime libraries unless `--include-runtime-libs` is set.",
        after_help = "\
Examples:
  rewind audit-blindspots --manifest manifest.json --syscall-log strace.log
  rewind audit-blindspots --manifest manifest.json --syscall-log strace.log --project-root . --json
  rewind audit-blindspots -- tests/test_native.py::test_ffi

See Also:
  rewind why-no-repro --help          Diagnose `outside_managed_boundary` or `replayable=false`
  rewind audit-build-syscalls --help  Audit Gradle task syscalls against declared I/O"
    )]
    AuditBlindspots(AuditBlindspotsArgs),

    /// Reconstruct causal Gradle task chain, missing producers, and failure signatures.
    #[command(
        long_about = "\
Intent & Outcome:
  Explain why a Gradle build failed by joining failure reports, cache fingerprint
  diffs, hermeticity reports, task I/O manifests, and logs into an upstream causal
  chain, missing producer hints, and Kotlin/Groovy fixes.

How It Works:
  Reads `build/reports/rewind/` artifacts plus optional `--log <PATH>`,
  reconstructs topological task order, identifies the first changed upstream task,
  and matches consumer missing-file errors to producer outputs.",
        after_help = "\
Examples:
  rewind why-failed --dir .
  rewind why-failed --dir examples/jvm-gradle-project --log build.log
  rewind why-failed --dir . --json

See Also:
  rewind diagnose --help                 Quick Layer 0 triage of `failure-report.json` / XML
  rewind diff-build-inputs --help        Inspect detailed per-task cache fingerprint diffs
  rewind suggest-task-annotations --help Generate Kotlin/Groovy `@Input`/`mustRunAfter` fixes"
    )]
    WhyFailed(WhyFailedArgs),

    /// Audit JVM classpath jars/directories for duplicate classes and ABI linkage errors.
    #[command(
        long_about = "\
Intent & Outcome:
  Diagnose `NoSuchMethodError`, `NoSuchFieldError`, `ClassNotFoundException`,
  `NoClassDefFoundError`, and shadowed classes/resources across a JVM classpath,
  pinpointing winning vs. shadowed JARs.

How It Works:
  Reads `--cp`, or for `--dir` uses the resolved Gradle test runtime classpath
  cached by an earlier `rewind check` (`.rewind-rt/cache/classpath`, ignored once a
  build file changes) and otherwise falls back to HEURISTIC discovery from build
  output directories (not the resolved runtime classpath; the output says which).
  Never launches Gradle. Parses `.class` constant pools and descriptors across
  directories and JARs in order, resolves `--symbol` / `--error` queries (printed
  first), and aggregates duplicates per (winner, shadowed) entry pair: conflicting
  (members differ), differing (bytes only) and identical (not a conflict).
  Missing or unreadable (corrupt/truncated) entries are listed and counted
  (`missingEntries`, `unreadableEntries`), never silently skipped.

Exit Codes:
  0  clean: no member-level conflict, every query resolved
  1  conflict: a duplicate class with different members, or a query proving the
     class is absent or the winning copy lacks the member
  2  incomplete (missing/unreadable entries without `--allow-missing`) or
     unusable (no readable entry)",
        after_help = "\
Examples:
  rewind audit-classpath --cp lib/a.jar:lib/b.jar --error 'NoSuchMethodError: com.example.Helper.run'
  rewind audit-classpath --dir . --symbol 'com.example.Helper#run' --json
  rewind audit-classpath --cp build/libs/a.jar:build/libs/b.jar --list-duplicates
  rewind audit-classpath --cp \"$CP\" --allow-missing

See Also:
  rewind diagnose --help  Surface classpath linkage failures from Gradle logs
  rewind check --help     Shuffle duplicate classpath entries (`--shuffle-classpath`)"
    )]
    AuditClasspath(AuditClasspathArgs),

    /// Delta-debug failing vs passing Gradle task execution orders into minimal conflicting pair.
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
  rewind bisect-tasks --dir . --passing-order :a:gen,:b:use --failing-order :b:use,:a:gen
  rewind bisect-tasks --dir . --seeds 10 --output-file build/libs/app.jar -- :a:gen :b:use
  rewind bisect-tasks --dir . --json

See Also:
  rewind check-build --help  Discover conflicting task orders across shuffled seeds
  rewind prove-build --help  Prove the minimal swap and emit `mustRunAfter` fixes"
    )]
    BisectTasks(BisectTasksArgs),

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
  the cached outputs against a clean build (only differing outputs are listed;
  identical ones are counted in `identicalOutputs`).

Verdict & Exit Codes (`verdict` in JSON; `relocatable` is true only for 0):
  0  relocatable       FROM-CACHE hit(s) in B and every compared output matched
  1  not_relocatable   B missed entries A stored, an output is missing, or an
                       output embeds an absolute workspace path
  1  not_reproducible  cache keys relocated, but outputs differ in content
                       (timestamps / manifest stamps) from a clean build
  2  inconclusive      no FROM-CACHE hit and nothing stored (cache disabled or
                       no cacheable task), or no outputs were compared",
        after_help = "\
Examples:
  rewind verify-cache --dir . -- assemble
  rewind verify-cache --dir . --output-path build/libs/app.jar --json -- build
  rewind verify-cache --dir examples/jvm-gradle-project -- build

See Also:
  rewind audit-relocatability --help     Audit path/host/VM-matrix leaks without cache hits
  rewind diff-artifacts --help           Compare two artifact outputs in detail
  rewind suggest-task-annotations --help Generate `@PathSensitive(PathSensitivity.RELATIVE)` fixes"
    )]
    VerifyCache(VerifyCacheArgs),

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
  rewind verify-inputs --dir . -- :compileJava
  rewind verify-inputs --dir . --sandbox symlink --allow gradle.properties -- :processResources
  rewind verify-inputs --dir . --json -- :genDocs

See Also:
  rewind audit-build-syscalls --help     Trace actual `openat`/`rename` syscalls vs declarations
  rewind suggest-task-annotations --help Generate `@InputFiles`/`@OutputDirectory` Kotlin/Groovy fixes"
    )]
    VerifyInputs(VerifyInputsArgs),

    /// Test Gradle task input normalization sensitivity (CRLF, whitespace, comments, ordering).
    #[command(
        long_about = "\
Intent & Outcome:
  Verify whether Gradle tasks ignore inconsequential input mutations (line
  endings, whitespace, comments, property order) without spurious cache misses or
  output diffs.

How It Works:
  Applies deterministic formatting mutations to `--input` files in isolated
  copies, runs the Gradle `<TASKS>`, and diffs `--output-path` artifacts against
  the baseline.",
        after_help = "\
Examples:
  rewind verify-normalizers --dir . --input src/main/resources/app.properties -- processResources
  rewind verify-normalizers --dir . --input config.txt --output-path build/libs/app.jar --json -- build

See Also:
  rewind fuzz-inputs --help     Fuzz timestamp/order/metadata input sensitivity
  rewind diff-artifacts --help  Inspect specific entry diffs in generated archives"
    )]
    VerifyNormalizers(VerifyNormalizersArgs),

    /// Fuzz Gradle task inputs (timestamps, line endings, entry order, metadata) for determinism.
    #[command(
        long_about = "\
Intent & Outcome:
  Fuzz declared or explicit task inputs over `--iterations` seeded perturbations
  to expose order sensitivity, timestamp leakage, or locale/encoding fragility in
  Gradle outputs.

How It Works:
  Mutates `--input` files across `--iterations` seeded perturbations (`--seed`),
  runs Gradle `<TASKS>`, and compares `--output-path` digests and diff categories
  against the baseline.",
        after_help = "\
Examples:
  rewind fuzz-inputs --dir . --input src/main/resources/data.json --iterations 5 -- assemble
  rewind fuzz-inputs --dir . --seed 42 --output-path build/libs/app.jar --json -- build

See Also:
  rewind verify-normalizers --help  Test structured CRLF/whitespace/comment normalization
  rewind check-build --help         Shuffle Gradle task execution order"
    )]
    FuzzInputs(FuzzInputsArgs),

    /// Audit Gradle outputs for absolute-path leakage across two different workspace roots.
    #[command(
        long_about = "\
Intent & Outcome:
  Detect whether Gradle outputs embed workspace paths, hostnames, or OS/locale
  metadata across distinct roots or `--vm-matrix` environments, reporting
  non-relocatable entries and `next:` pointers.

How It Works:
  Builds `<TASKS>` cleanly across distinct workspace roots (optionally inside
  `--vm` or a `--vm-matrix` of Linux/JDK environments) and diffs `--output-path`
  artifacts to flag `embedded_absolute_path` and other leaks.

Verdict & Exit Codes (`verdict` in JSON; `relocatable` is true only for 0):
  0  relocatable      every compared output matched (timestamp-only zip
                      differences are tolerated and counted)
  1  not_relocatable  an output differs between the two workspace paths
                      (embedded path or other content) or is missing
  2  inconclusive     no outputs were found to compare
  A build that fails in either workspace is an error (exit 1), never a pass.",
        after_help = "\
Examples:
  rewind audit-relocatability --dir . -- assemble
  rewind audit-relocatability --dir . --output-path build/libs/app.jar --json -- build

See Also:
  rewind verify-cache --help             Verify `FROM-CACHE` hits across distinct workspaces
  rewind diff-artifacts --help           Compare two specific outputs byte-for-byte
  rewind suggest-task-annotations --help Emit `@PathSensitive(PathSensitivity.RELATIVE)` fixes"
    )]
    AuditRelocatability(AuditRelocatabilityArgs),

    /// Diff Gradle task cache fingerprints between previous and current builds.
    #[command(
        long_about = "\
Intent & Outcome:
  Pinpoint which input file, property, dependency hash, or absolute path leak
  invalidated a Gradle task's cache key between two builds.

How It Works:
  Compares `--baseline` (`cache-fingerprints.prev.json`) against `--current`
  (`cache-fingerprints.json`), classifying changed files, properties,
  dependencies, and absolute-path leaks per task.",
        after_help = "\
Examples:
  rewind diff-build-inputs --dir .
  rewind diff-build-inputs --baseline prev.json --current curr.json --json
  rewind diff-build-inputs --dir examples/jvm-gradle-project

See Also:
  rewind why-failed --help               Correlate fingerprint diffs with task failures
  rewind suggest-task-annotations --help Generate `@PathSensitive`/`@Input` Kotlin/Groovy fixes"
    )]
    DiffBuildInputs(DiffBuildInputsArgs),

    /// Emit concrete Kotlin & Groovy Gradle task annotations and ordering fixes from reports.
    #[command(
        long_about = "\
Intent & Outcome:
  Generate copy-pasteable Kotlin DSL and Groovy DSL Gradle fixes (`@PathSensitive`,
  `@InputFiles`, `@OutputDirectory`, `mustRunAfter`, `@CacheableTask`) directly
  from Rewind diagnostic reports.

How It Works:
  Reads `hermeticity-report.json` and `cache-fingerprints.json`, deduplicates
  anti-patterns (path leaks, undeclared outputs, task overlaps, order conflicts),
  and emits both Kotlin and Groovy snippets.",
        after_help = "\
Examples:
  rewind suggest-task-annotations --dir .
  rewind suggest-task-annotations --hermeticity hermeticity-report.json --fingerprints cache-fingerprints.json
  rewind suggest-task-annotations --dir . --json

See Also:
  rewind why-failed --help            Trace build failure causal chain
  rewind diff-build-inputs --help     Inspect raw fingerprint differences per task
  rewind audit-relocatability --help  Detect path-dependent outputs before annotating"
    )]
    SuggestTaskAnnotations(SuggestTaskAnnotationsArgs),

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
  rewind bisect-change --good v1.0.0 --bad HEAD -- ./gradlew test
  rewind bisect-change --dir . --good HEAD~10 --json -- sh -c 'cargo test'
  rewind bisect-change --good abc1234 -- ./check.sh

See Also:
  rewind check-history --help  Compare incremental vs clean Gradle outputs per commit
  rewind prove --help          Prove causality on the failing commit"
    )]
    BisectChange(BisectChangeArgs),

    /// Walk recent git commits comparing incremental vs clean Gradle build outputs.
    #[command(
        long_about = "\
Intent & Outcome:
  Detect stale incremental build state or cache poisoning across recent git
  commits by flagging commits where incremental and clean builds diverge.

How It Works:
  Walks the last `--commits` revisions up to `--rev`, running `<TASKS>`
  incrementally in a persistent workspace while comparing exit codes and
  `--output-path` SHA-256 digests against fresh clean builds.",
        after_help = "\
Examples:
  rewind check-history --dir . --commits 5 -- assemble
  rewind check-history --dir . --rev main --commits 8 --output-path build/libs/app.jar --json -- build

See Also:
  rewind bisect-change --help  Binary-search a single command regression across git history
  rewind verify-cache --help   Test Gradle build cache relocatability across directories"
    )]
    CheckHistory(CheckHistoryArgs),

    /// Construct or verify a counterfactual causal proof (`rewind-proof/v1`) for a failing run.
    #[command(
        long_about = "\
Intent & Outcome:
  Construct a machine-verifiable 1-step counterfactual proof (`rewind-proof/v1`:
  `PROVEN_CAUSAL`, `PROVEN_PERTURBATION_CAUSAL`, or `PROVEN_INPUT_CAUSAL`) for a
  failing run, or `--verify` an existing `proof.json` to confirm a fix (`FIXED`).

How It Works:
  Uses `--mode` (`auto`, `schedule`, `perturbation`, `env`) to search branch
  points, forks passing/failing twin runs with identical prefixes (accelerated
  via `--snapshot-mode` / `--no-warm-pool`), checks replay parity, and writes
  `proof.json`. `--verify` re-executes the proof on the current code: `FIXED`
  needs fresh evidence-eligible passes that reach the pivot sites with every
  alternative order there exercised (decision receipts) or not enabled; a
  matching failure re-proves the bug with fresh twins; anything else is
  `INCONCLUSIVE` with a specific `causeKind`. Exit code 0 only for `FIXED`.",
        after_help = "\
Examples:
  rewind prove a1b2c3d4 --json
  rewind prove a1b2c3d4 --mode perturbation --max-probes 32
  rewind prove --verify .rewind-rt/runs/a1b2c3d4/proof.json --json

See Also:
  rewind where --help       Inspect thread/lock state at the proven pivot step
  rewind prove-build --help Construct & verify a counterfactual proof for Gradle tasks
  rewind repro --help       Run full capsule reproduction + automatic proof pipeline"
    )]
    Prove(ProveArgs),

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
  rewind prove-build --dir . --passing-order :a,:b,:c --failing-order :c,:b,:a --json
  rewind prove-build --dir examples/jvm-gradle-project --seeds 10 -- :sub-a:gen :sub-b:use
  rewind prove-build --dir . --output-file build/libs/app.jar --out proof.json -- assemble

See Also:
  rewind check-build --help   Shuffle task graphs and detect conflicting task pairs
  rewind bisect-tasks --help  Delta-debug conflicting pairs without proof generation
  rewind prove --help         Re-verify any `proof.json` with `--verify`"
    )]
    ProveBuild(ProveBuildArgs),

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
  rewind audit-build-syscalls --dir . --syscall-log strace.log --json
  rewind audit-build-syscalls --dir . --vm --criu-vm rewind-linux -- :compileJava
  rewind audit-build-syscalls --dir . --fingerprints build/reports/rewind/cache-fingerprints.json -- build

See Also:
  rewind verify-inputs --help     Verify declared task inputs in an isolated allowlist sandbox
  rewind audit-blindspots --help  Audit native/JNI opens against a runtime `manifest.json`"
    )]
    AuditBuildSyscalls(AuditBuildSyscallsArgs),

    /// Probe host CoW filesystem, CRIU, open-source VM runtimes, and cached Linux JDKs.
    #[command(
        long_about = "\
Intent & Outcome:
  Report which snapshot tools the host has. Only `turbo` (in-process prefix
  replay; no process image) is implemented: `criu` and `vm` are listed with the
  detected tools and marked not implemented (they are refused). Also reports
  APFS/reflink CoW and the Lima VM + cached Linux JDK used by
  `check-build --vm-offline`, with `next:` pointers.

How It Works:
  Probes host OS/arch, filesystem reflink/clone support, `criu`, `limactl`, Apple
  `container`, `vfkit`, `firecracker`, and `colima` (inspecting `--criu-vm` when
  set), plus `REWIND_TOOLCHAINS_DIR` for cached Linux JDKs.",
        after_help = "\
Examples:
  rewind snapshot-doctor
  rewind snapshot-doctor --criu-vm rewind-criu --json
  rewind snapshot-doctor --json

See Also:
  rewind jdk-fetch --help    Download/cache hermetic OpenJDKs (`linux`/`darwin`)
  rewind fork --help         Use `--snapshot-mode turbo` for deep-prefix forks (criu/vm are refused)
  rewind check-build --help  Use `--snapshot-mode` or `--vm` for Gradle task builds"
    )]
    SnapshotDoctor(SnapshotDoctorArgs),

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
  rewind jdk-fetch --list --json
  rewind jdk-fetch --vendor temurin --version 21
  rewind jdk-fetch --vendor zulu-crac --version 21 --os linux --arch arm64 --json

See Also:
  rewind snapshot-doctor --help  Verify CRIU/VM readiness alongside cached Linux JDKs
  rewind check --help            Run tests under `--jdk-vendor` and `--jdk-version`"
    )]
    JdkFetch(JdkFetchArgs),

    /// Hunt compiled JVM test classes for flaky tests (order, NonDex, clock/tz/locale, schedule probes).
    #[command(
        long_about = "\
Intent & Outcome:
  Find tests that WILL flake without being told which ones: probe every compiled JVM
  test class under deterministic perturbations, admit only failures that replay to
  the same eventHash and have a passing twin, and print a category, a fix hint and a
  `rewind check` repro command for each.

How It Works:
  Phase 0 finds compiled test classes (`--test-classes`, else each Gradle/Maven
  module's `build/classes/*/test` or `target/test-classes`; nothing is compiled for
  you). Phase 1 enumerates @Test methods from bytecode and builds risk profiles.
  Phase 2 runs an unperturbed baseline per class (classes that fail it are reported
  and not probed), then a Thompson bandit (`--seed`) picks the next arm from
  nondex_shuffle, tuscan_order (method order, twice-in-one-JVM, isolation,
  cross-class order), clock_deadline_margin (clock epochs, time zones, locales,
  clock chaos, step cost), pos_schedule, syncp_race_witness and
  stale_reads_weak_cas, learning from hits. Phase 3 attributes each failure to a
  test method, replays it and runs a passing twin, then gates it against the run
  store (`--store`). Stops at `--budget` probe runs (0 = auto) or `--time-budget`.
  Bazel and Python suites are listed as not executed.

Exit codes: 0 = probes ran and nothing was admitted; 1 = a flaky test was admitted;
  2 = inconclusive (nothing compiled, every class failed its baseline, or no valid probe).
  `--plan-only` prints the probe plan without running a JVM. `--candidates` gates
  externally produced candidates against `--store` only (no probes).",
        after_help = "\
Examples:
  rewind unleash --dir . --jobs 2 --out build/reports/rewind/unleash.json
  rewind unleash --dir . --cp \"build/classes/java/main:build/classes/java/test:$(cat cp.txt)\" --test-classes build/classes/java/test
  rewind unleash --dir . --plan-only --include 'com.acme.*'
  rewind unleash --dir . --arms nondex_shuffle,tuscan_order --time-budget 5m

See Also:
  rewind check --help           Re-run an admitted flake with 200 seeds
  rewind bisect-order --help    Find the polluter of an order-dependent victim"
    )]
    Unleash(UnleashArgs),

    /// Wrap a Bazel test target (`--run_under`) with zero-pollution Rewind instrumentation and failure capture.
    #[command(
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
  rewind bazel-wrap --always-emit-report --json -- python3 tests/test_race.py

See Also:
  rewind repro --help  Reproduce and localize a captured capsule failure
  rewind check --help  Run direct deterministic schedule sweeps outside Bazel"
    )]
    BazelWrap(BazelWrapArgs),

    /// Install, inspect, or remove always-on failure-only Maven profiling in `.mvn/extensions.xml` & `.mvn/jvm.config`.
    #[command(
        long_about = "\
Intent & Outcome:
  Configure always-on failure-only Rewind profiling for a Maven workspace in
  `.mvn/extensions.xml` and `.mvn/jvm.config`, inspect `--status`, or
  `--uninstall` Rewind's managed entries without disturbing user settings.

  NOTE: the Rewind Maven extension (`dev.rewind:rewind-maven-extension`) is not
  shipped with this release. `--always-on` first checks that its jar is in the
  local Maven repository (`-Dmaven.repo.local` from `.mvn/maven.config`,
  `.mvn/jvm.config` or MAVEN_OPTS, else `~/.m2/settings.xml`, else
  `~/.m2/repository`); if it is not, it writes nothing and exits 1, because Maven
  refuses to start when a core extension cannot be resolved. A `pom.xml` is
  required. What works for Maven today: `rewind check` from the Maven project
  root after `mvn test-compile`, and `rewind import-failure --input
  target/surefire-reports/TEST-<Class>.xml`.

How It Works:
  Upserts comment-delimited `dev.rewind:rewind-maven-extension` blocks in
  `.mvn/extensions.xml` and `-Drewind.*` JVM flags (`--profile-tier`, `--agent-jar`)
  in `.mvn/jvm.config`, or strips only Rewind-owned blocks/flags on `--uninstall`.
  `--status` reports `installed` (configured) and `resolvable` (jar present)
  separately and warns when a configured extension cannot resolve.
  `--always-on`, `--uninstall` and `--status` are mutually exclusive; with none of
  them, install-maven prints the status, changes nothing, and exits 2.",
        after_help = "\
Examples:
  rewind install-maven --dir . --status --json
  rewind install-maven --dir . --uninstall
  rewind install-maven --dir . --always-on   # only if the extension jar is in your local repository

See Also:
  rewind install-gradle --help  Install always-on failure-only Gradle profiling
  rewind install-pytest --help  Install always-on failure-only pytest hook"
    )]
    InstallMaven(InstallMavenArgs),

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
  disk writes and failures record `.rewind/pytest-last-failure.json`.
  `--always-on` (the default), `--uninstall` and `--status` are mutually exclusive.",
        after_help = "\
Examples:
  rewind install-pytest --dir . --always-on
  rewind install-pytest --dir . --status --json
  rewind install-pytest --dir . --uninstall

See Also:
  rewind install-maven --help  Configure always-on Maven profiling
  rewind check --help          Run deterministic Python concurrency checks"
    )]
    InstallPytest(InstallPytestArgs),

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
  rewind verify-config-cache --dir . -- build
  rewind verify-config-cache --dir . --problems warn --json -- check
  rewind verify-config-cache --dir . --no-clear-cache -- :app:test

See Also:
  rewind verify-cache --help             Test Gradle build-cache relocatability across directories
  rewind audit-bytecode --help           Audit compiled Gradle task bytecode for unhermetic APIs"
    )]
    VerifyConfigCache(VerifyConfigCacheArgs),

    /// Verify Gradle incremental compilation parity against a clean `--rerun-tasks` build.
    #[command(
        long_about = "\
Intent & Outcome:
  Detect incremental-compilation drift where an incremental Gradle build produces
  different `.class` ABI signatures, annotations, or bytecode than a clean
  `--rerun-tasks --no-build-cache` build. `verdict` is `match` (exit 0),
  `diverged` (exit 1), or `inconclusive` (exit 2: a build failed, no class was
  compared, a `--class-dir` was missing, or a directory could not be scanned).

How It Works:
  Executes an incremental `./gradlew` compile (`classes testClasses` by default),
  snapshots compiled `.class` ABI fingerprints, runs a clean `--rerun-tasks`
  build, and compares every class while filtering harmless constant-pool reordering.
  `--max-findings` only limits the listed findings; `totalFindings` counts all.",
        after_help = "\
Examples:
  rewind verify-ic --dir .
  rewind verify-ic --dir . --max-findings 64 --json -- classes testClasses
  rewind verify-ic --dir . --class-dir app/build/classes/java/main -- :app:compileJava

See Also:
  rewind verify-cache --help             Verify build-cache relocatability across workspaces
  rewind verify-config-cache --help      Verify Gradle Configuration Cache reuse"
    )]
    VerifyIc(VerifyIcArgs),

    /// Synthesize a binary `capsule-v2.bin`, `ExpectedSignature`, and `FaultSpecV1` from CI logs or JUnit XML.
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
  first (a notice gives the count) unless `--select <N|TEST_ID>` picks another.
  No fault spec inferred: nothing is written and a file left at `--out-fault-spec`
  by an earlier run is removed.",
        after_help = "\
Examples:
  rewind import-failure --input build/test-results/test/TEST-AppTest.xml --out-capsule .rewind/capsule-v2.bin
  rewind import-failure --log 'java.lang.AssertionError: boom' --out-signature sig.json --json
  rewind import-failure --input ci.log --out-capsule cap.bin --out-fault-spec faults.json
  rewind import-failure --input TEST-suite.xml --select com.acme.FooTest#bar --out-capsule cap.bin

See Also:
  rewind repro --help          Reproduce a captured capsule locally
  rewind classify-diff --help  Separate diff regressions from pre-existing flakes"
    )]
    ImportFailure(ImportFailureArgs),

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
  and incorporates optional `--flake-axis` evidence (DeFlaker-style impact analysis).
  `pre_existing_flake` requires evidence: `--coverage` data showing no overlap with
  the diff, or a diff touching only docs/licence/metadata files. A flake axis
  without coverage yields `needs_verification`; build/dependency manifest changes
  (pom.xml, build.gradle, Cargo.toml, lockfiles, ...) always need verification.",
        after_help = "\
Examples:
  rewind classify-diff --git-range HEAD~1..HEAD --test-id com.acme.OrderTest#testPay --stack-frame 'com.acme.OrderService.pay(OrderService.java:42)'
  rewind classify-diff --diff pr.patch --coverage coverage.json --json
  rewind classify-diff --diff pr.patch --test-id com.acme.CacheTest#testPut --flake-axis thread_or_async_schedule_race

See Also:
  rewind triage --help          Classify an individual failing test or run ID
  rewind import-failure --help  Import CI failures before diff classification"
    )]
    ClassifyDiff(ClassifyDiffArgs),

    /// Statically audit JVM bytecode (`.class` files and JARs) for concurrency bugs and Gradle task hazards.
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
  3  no findings, but the analysis is incomplete: some class files could not be
     parsed (`parse failure:` lines / `parseFailures` in --json) or a detector
     left work unfinished (`incomplete: analysis note:` lines / `analysisNotes`)",
        after_help = "\
Examples:
  rewind audit-bytecode --project-dir . --gradle --json
  rewind audit-bytecode --classpath build/classes/java/main --write-summary .rewind/class-summary-v1.bin
  rewind audit-bytecode -c app.jar --java-release 21 --json

See Also:
  rewind slice-crash --help          Slice a crash trace to surgical BCI breakpoints
  rewind verify-config-cache --help  Prove Gradle Configuration Cache compatibility"
    )]
    AuditBytecode(AuditBytecodeArgs),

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
  outputs surgical breakpoints and conflict sites with `next:` commands.
  A missing or unsupported `--classpath` entry, or a trace none of whose frames
  are found in the classpath, is an error (exit 1) and writes no target-bci-set.
  Frames that resolve but yield no breakpoints exit 1 without `next:` advice and
  without writing `--output-bci-set`.",
        after_help = "\
Examples:
  rewind slice-crash --classpath build/classes/java/main --stack-trace-file crash.txt --output-bci-set target-bci.json --json
  rewind slice-crash -c build/classes/java/main --stack-trace 'java.lang.NullPointerException\\n\\tat com.example.App.run(App.java:42)'

See Also:
  rewind check --help           Run surgical schedule search with `--strategy surgical --target-bci-set`
  rewind audit-bytecode --help  Scan compiled bytecode for concurrency and Gradle hazards"
    )]
    SliceCrash(SliceCrashArgs),
}

fn dispatch(cli: RewindUnifiedCli) -> anyhow::Result<i32> {
    match cli.command {
        RewindCommand::Diagnose(args) => handle_diagnose(&args),
        RewindCommand::Repro(args) => handle_repro(&args),
        RewindCommand::Triage(args) => handle_triage(&args),
        RewindCommand::Check(args) => handle_check_unified(&args),
        RewindCommand::Where(args) => handle_where(&args),
        RewindCommand::WhyNoRepro(args) => handle_why_no_repro(&args),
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
        RewindCommand::Confirm(args) => handle_confirm(&args),
        RewindCommand::SleepSweep(args) => handle_sleep_sweep(&args),
        RewindCommand::BisectTime(args) => handle_bisect_time(&args),
        RewindCommand::SweepQueueDelay(args) => handle_queue_delay_sweep(&args),
        RewindCommand::FaultSpec(args) => handle_fault_spec(&args),
        RewindCommand::SweepEnv(args) => handle_sweep_env(&args),
        RewindCommand::ReplayFork(args) => handle_replay_fork(&args),
        RewindCommand::Cluster(args) => handle_cluster(&args),
        RewindCommand::Scan(args) => handle_scan(&args),
        RewindCommand::AuditBlindspots(args) => handle_audit_blindspots(&args),
        RewindCommand::WhyFailed(args) => handle_why_failed(&args),
        RewindCommand::AuditClasspath(args) => handle_audit_classpath(&args),
        RewindCommand::BisectTasks(args) => handle_bisect_tasks(&args),
        RewindCommand::VerifyCache(args) => handle_verify_cache(&args),
        RewindCommand::VerifyInputs(args) => handle_verify_inputs(&args),
        RewindCommand::VerifyNormalizers(args) => handle_verify_normalizers(&args),
        RewindCommand::FuzzInputs(args) => handle_fuzz_inputs(&args),
        RewindCommand::AuditRelocatability(args) => handle_audit_relocatability(&args),
        RewindCommand::DiffBuildInputs(args) => handle_diff_build_inputs(&args),
        RewindCommand::SuggestTaskAnnotations(args) => handle_suggest_task_annotations(&args),
        RewindCommand::BisectChange(args) => handle_bisect_change(&args),
        RewindCommand::CheckHistory(args) => handle_check_history(&args),
        RewindCommand::Prove(args) => handle_prove(&args),
        RewindCommand::ProveBuild(args) => handle_prove_build(&args),
        RewindCommand::AuditBuildSyscalls(args) => handle_audit_build_syscalls(&args),
        RewindCommand::SnapshotDoctor(args) => handle_snapshot_doctor(&args),
        RewindCommand::JdkFetch(args) => handle_jdk_fetch(&args),
        RewindCommand::Unleash(args) => handle_unleash(&args),
        RewindCommand::BazelWrap(args) => handle_bazel_wrap(&args),
        RewindCommand::InstallMaven(args) => handle_install_maven(&args),
        RewindCommand::InstallPytest(args) => handle_install_pytest(&args),
        RewindCommand::VerifyConfigCache(args) => handle_verify_config_cache(&args),
        RewindCommand::VerifyIc(args) => handle_verify_ic(&args),
        RewindCommand::ImportFailure(args) => handle_import_failure(&args),
        RewindCommand::ClassifyDiff(args) => handle_classify_diff(&args),
        RewindCommand::AuditBytecode(args) => handle_audit_bytecode(&args),
        RewindCommand::SliceCrash(args) => handle_slice_crash(&args),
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

fn cli_command() -> Command {
    let mut cmd = RewindUnifiedCli::command();
    enrich_runtime_arg_helps(&mut cmd);
    cmd
}

fn main() {
    let matches = cli_command().get_matches();
    let mut cli = RewindUnifiedCli::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());
    if let RewindCommand::Check(c) = &mut cli.command {
        c.check.apply_seeds_source(rewind_cli_common::cli::subcommand_arg_from_command_line(
            &matches, "check", "seeds",
        ));
    }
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

        // Verify all 59 subcommands and key flags parse cleanly.
        let parse_cases: &[(&[&str], fn(&RewindCommand) -> bool)] = &[
            (&["rewind", "diagnose", "--dir", ".", "--log", "build.log"], |c| matches!(c, RewindCommand::Diagnose(_))),
            (&["rewind", "repro", "--last", "--dir", ".", "--seeds", "50", "--json"], |c| matches!(c, RewindCommand::Repro(_))),
            (&["rewind", "triage", "--log", "build.log", "--json"], |c| matches!(c, RewindCommand::Triage(_))),
            (&["rewind", "check", "--strategy", "exhaustive", "--max-preemptions", "2", "--", "t.py"], |c| matches!(c, RewindCommand::Check(_))),
            (&["rewind", "where", "abcd1234"], |c| matches!(c, RewindCommand::Where(_))),
            (&["rewind", "why-no-repro", "abcd1234", "--capsule", "c.json", "--json", "--all-runs"], |c| matches!(c, RewindCommand::WhyNoRepro(a) if a.all_runs)),
            (&["rewind", "events", "abcd1234"], |c| matches!(c, RewindCommand::Events(_))),
            (&["rewind", "replay", "abcd1234"], |c| matches!(c, RewindCommand::Replay(_))),
            (&["rewind", "fork", "abcd1234", "5"], |c| matches!(c, RewindCommand::Fork(_))),
            (&["rewind", "fork-sweep", "abcd1234", "--from", "0", "--to", "5"], |c| matches!(c, RewindCommand::ForkSweep(_))),
            (&["rewind", "check-build", "--seeds", "5", "--", "build"], |c| matches!(c, RewindCommand::CheckBuild(_))),
            (&["rewind", "bisect-order", "--", "a", "b"], |c| matches!(c, RewindCommand::BisectOrder(_))),
            (&["rewind", "bisect-parallel", "--", "a", "b"], |c| matches!(c, RewindCommand::BisectParallel(_))),
            (&["rewind", "minimize", "abcd1234"], |c| matches!(c, RewindCommand::Minimize(_))),
            (&["rewind", "diff-runs", "abcd1111", "efgh2222"], |c| matches!(c, RewindCommand::DiffRuns(_))),
            (&["rewind", "diff-artifacts", "a.jar", "b.jar", "--writers", "m.json"], |c| matches!(c, RewindCommand::DiffArtifacts(_))),
            (&["rewind", "ls"], |c| matches!(c, RewindCommand::Ls(_))),
            (&["rewind", "jvm", "ls"], |c| matches!(c, RewindCommand::Jvm(_))),
            (&["rewind", "py", "ls"], |c| matches!(c, RewindCommand::Py(_))),
            (&["rewind", "install-skills", "--target", "claude"], |c| matches!(c, RewindCommand::InstallSkills(_))),
            (&["rewind", "uninstall-plugin", "--target", "claude"], |c| matches!(c, RewindCommand::UninstallPlugin(_))),
            (&["rewind", "install-gradle"], |c| matches!(c, RewindCommand::InstallGradle(_))),
            (&["rewind", "confirm", "abcd1234", "--attempts", "4", "--json"], |c| matches!(c, RewindCommand::Confirm(_))),
            (&["rewind", "sleep-sweep", "--", "tests/test_sleep.py::test_a"], |c| matches!(c, RewindCommand::SleepSweep(_))),
            (&["rewind", "bisect-time", "--from-epoch", "2024-01-01", "--to-epoch", "2026-01-01", "--probe-presets", "--", "t.py"], |c| matches!(c, RewindCommand::BisectTime(_))),
            (&["rewind", "sweep-queue-delay", "--queue-delay-min-ms", "0", "--queue-delay-max-ms", "1000", "--", "t.py"], |c| matches!(c, RewindCommand::SweepQueueDelay(_))),
            (&["rewind", "fault-spec", "--from-trace", "trace.log", "--json"], |c| matches!(c, RewindCommand::FaultSpec(_))),
            (&["rewind", "sweep-env", "--all-factors", "--", "tests/test_env.py::test_a"], |c| matches!(c, RewindCommand::SweepEnv(_))),
            (&["rewind", "replay-fork", "--junit-xml-dir", "xml", "--dry-run", "--json"], |c| matches!(c, RewindCommand::ReplayFork(_))),
            (&["rewind", "cluster", "--limit", "50", "--json"], |c| matches!(c, RewindCommand::Cluster(_))),
            (&["rewind", "scan", "--dir", ".", "--limit", "20", "--json"], |c| matches!(c, RewindCommand::Scan(_))),
            (&["rewind", "audit-blindspots", "--manifest", "m.json", "--syscall-log", "s.log", "--json"], |c| matches!(c, RewindCommand::AuditBlindspots(_))),
            (&["rewind", "why-failed", "--dir", ".", "--log", "build.log", "--json"], |c| matches!(c, RewindCommand::WhyFailed(_))),
            (&["rewind", "audit-classpath", "--cp", "a.jar:b.jar", "--symbol", "com.Foo#bar", "--json"], |c| matches!(c, RewindCommand::AuditClasspath(_))),
            (&["rewind", "bisect-tasks", "--passing-order", ":a,:b", "--failing-order", ":b,:a", "--json"], |c| matches!(c, RewindCommand::BisectTasks(_))),
            (&["rewind", "verify-cache", "--dir", ".", "--output-path", "a.jar", "--", "build"], |c| matches!(c, RewindCommand::VerifyCache(_))),
            (&["rewind", "verify-inputs", "--dir", ".", "--sandbox", "symlink", "--", ":compileJava"], |c| matches!(c, RewindCommand::VerifyInputs(_))),
            (&["rewind", "verify-normalizers", "--dir", ".", "--input", "a.properties", "--", "processResources"], |c| matches!(c, RewindCommand::VerifyNormalizers(_))),
            (&["rewind", "fuzz-inputs", "--dir", ".", "--input", "a.json", "--iterations", "3", "--", "assemble"], |c| matches!(c, RewindCommand::FuzzInputs(_))),
            (&["rewind", "audit-relocatability", "--dir", ".", "--output-path", "a.jar", "--", "assemble"], |c| matches!(c, RewindCommand::AuditRelocatability(_))),
            (&["rewind", "diff-build-inputs", "--dir", ".", "--json"], |c| matches!(c, RewindCommand::DiffBuildInputs(_))),
            (&["rewind", "suggest-task-annotations", "--dir", ".", "--json"], |c| matches!(c, RewindCommand::SuggestTaskAnnotations(_))),
            (&["rewind", "bisect-change", "--good", "HEAD~1", "--bad", "HEAD", "--", "true"], |c| matches!(c, RewindCommand::BisectChange(_))),
            (&["rewind", "check-history", "--dir", ".", "--commits", "3", "--", "assemble"], |c| matches!(c, RewindCommand::CheckHistory(_))),
            (&["rewind", "prove", "abcd1234", "--mode", "schedule", "--json"], |c| matches!(c, RewindCommand::Prove(_))),
            (&["rewind", "prove-build", "--dir", ".", "--passing-order", ":a,:b", "--failing-order", ":b,:a", "--json"], |c| matches!(c, RewindCommand::ProveBuild(_))),
            (&["rewind", "audit-build-syscalls", "--dir", ".", "--syscall-log", "strace.log", "--json"], |c| matches!(c, RewindCommand::AuditBuildSyscalls(_))),
            (&["rewind", "snapshot-doctor", "--criu-vm", "rewind-criu", "--json"], |c| matches!(c, RewindCommand::SnapshotDoctor(_))),
            (&["rewind", "jdk-fetch", "--list", "--json"], |c| matches!(c, RewindCommand::JdkFetch(_))),
            (&["rewind", "unleash", "--dir", ".", "--budget", "16", "--seed", "7", "--json"], |c| matches!(c, RewindCommand::Unleash(_))),
            (&["rewind", "bazel-wrap", "--seed", "3", "--strategy", "pct", "--runtime", "jvm", "--", "app_test"], |c| matches!(c, RewindCommand::BazelWrap(_))),
            (&["rewind", "install-maven", "--dir", ".", "--status", "--json"], |c| matches!(c, RewindCommand::InstallMaven(_))),
            (&["rewind", "install-pytest", "--dir", ".", "--status", "--json"], |c| matches!(c, RewindCommand::InstallPytest(_))),
            (&["rewind", "verify-config-cache", "--dir", ".", "--problems", "warn", "--json", "--", "build"], |c| matches!(c, RewindCommand::VerifyConfigCache(_))),
            (&["rewind", "verify-ic", "--dir", ".", "--max-findings", "64", "--json", "--", "classes"], |c| matches!(c, RewindCommand::VerifyIc(_))),
            (&["rewind", "import-failure", "--log", "AssertionError: boom", "--json"], |c| matches!(c, RewindCommand::ImportFailure(_))),
            (&["rewind", "classify-diff", "--diff-text", "--- a/Foo.java\n+++ b/Foo.java", "--test-id", "FooTest#t", "--json"], |c| matches!(c, RewindCommand::ClassifyDiff(_))),
            (&["rewind", "audit-bytecode", "--project-dir", ".", "--gradle", "--json"], |c| matches!(c, RewindCommand::AuditBytecode(_))),
            (&["rewind", "slice-crash", "--classpath", "build/classes", "--stack-trace", "NPE", "--json"], |c| matches!(c, RewindCommand::SliceCrash(_))),
        ];
        assert_eq!(parse_cases.len(), 59);
        for (argv, pred) in parse_cases {
            let parsed = RewindUnifiedCli::try_parse_from(*argv)
                .unwrap_or_else(|e| panic!("failed parsing {argv:?}: {e}"));
            assert!(pred(&parsed.command), "unexpected variant for {argv:?}");
        }

        // Verify snapshot, VM, and hermetic JDK flags parse across all enabled subcommands.
        match RewindUnifiedCli::try_parse_from([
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
                    p.snapshot.snapshot_mode,
                    rewind_cli_common::cli::CliSnapshotMode::Criu
                );
                assert_eq!(p.snapshot.criu_vm.as_deref(), Some("rewind-criu"));
                assert_eq!(p.snapshot.snapshot_threshold_steps, Some(150));
            }
            _ => panic!("expected prove"),
        }

        match RewindUnifiedCli::try_parse_from([
            "rewind",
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
            RewindCommand::Fork(f) => {
                assert_eq!(
                    f.fork.snapshot.snapshot_mode,
                    rewind_cli_common::cli::CliSnapshotMode::Turbo
                );
                assert_eq!(f.fork.snapshot.criu_vm.as_deref(), Some("rewind-vm"));
                assert_eq!(f.fork.snapshot.snapshot_threshold_steps, Some(64));
                assert_eq!(f.jvm.jdk_vendor, Some(rewindjvm_cli::CliJdkVendor::Temurin));
                assert_eq!(f.jvm.jdk_version, Some(21));
            }
            _ => panic!("expected fork"),
        }

        match RewindUnifiedCli::try_parse_from([
            "rewind",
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
            RewindCommand::ForkSweep(fs) => {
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
            _ => panic!("expected fork-sweep"),
        }

        match RewindUnifiedCli::try_parse_from([
            "rewind",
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
            RewindCommand::Minimize(m) => {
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
            _ => panic!("expected minimize"),
        }

        match RewindUnifiedCli::try_parse_from([
            "rewind",
            "check-build",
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
            RewindCommand::CheckBuild(cb) => {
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
            _ => panic!("expected check-build"),
        }

        match RewindUnifiedCli::try_parse_from([
            "rewind",
            "verify-inputs",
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
            RewindCommand::VerifyInputs(vi) => {
                assert!(vi.vm);
                assert!(vi.vm_offline);
                assert_eq!(vi.criu_vm.as_deref(), Some("lima-sandbox"));
            }
            _ => panic!("expected verify-inputs"),
        }

        match RewindUnifiedCli::try_parse_from([
            "rewind",
            "audit-relocatability",
            "--vm-matrix",
            "--criu-vm",
            "lima-ext4",
            "--",
            "build",
        ])
        .unwrap()
        .command
        {
            RewindCommand::AuditRelocatability(ar) => {
                assert!(ar.vm_matrix);
                assert_eq!(ar.criu_vm.as_deref(), Some("lima-ext4"));
            }
            _ => panic!("expected audit-relocatability"),
        }

        match RewindUnifiedCli::try_parse_from([
            "rewind",
            "audit-build-syscalls",
            "--vm",
            "--criu-vm",
            "lima-strace",
            "--",
            ":compileJava",
        ])
        .unwrap()
        .command
        {
            RewindCommand::AuditBuildSyscalls(ab) => {
                assert!(ab.vm);
                assert_eq!(ab.criu_vm.as_deref(), Some("lima-strace"));
            }
            _ => panic!("expected audit-build-syscalls"),
        }

        match RewindUnifiedCli::try_parse_from([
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

        // Verify queue-delay aliases and prove network/async flags parse cleanly.
        assert!(matches!(
            RewindUnifiedCli::try_parse_from(["rewind", "queue-delay-sweep", "--", "t.py"])
                .unwrap()
                .command,
            RewindCommand::SweepQueueDelay(_)
        ));
        assert!(matches!(
            RewindUnifiedCli::try_parse_from([
                "rewind",
                "bisect-time",
                "--queue-delay",
                "--queue-delay-max-ms",
                "500",
                "--",
                "t.py",
            ])
            .unwrap()
            .command,
            RewindCommand::BisectTime(_)
        ));
        assert!(matches!(
            RewindUnifiedCli::try_parse_from([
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

        match RewindUnifiedCli::try_parse_from([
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

        match RewindUnifiedCli::try_parse_from([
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
            top_help.contains("Commands by Workflow:")
                && top_help.contains("Quick Start")
                && top_help.contains("rewind <command> --help"),
            "top-level --help missing SOT index sections:\n{top_help}"
        );
        for stale in ["--spurious-wakeups", "--detect-lock-cycles", "\nCommands:\n"] {
            assert!(
                !top_help.contains(stale),
                "top-level --help should delegate flag details to subcommands, found `{stale}`:\n{top_help}"
            );
        }

        let expected_subcommands = [
            "diagnose",
            "repro",
            "triage",
            "check",
            "where",
            "why-no-repro",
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
            "confirm",
            "sleep-sweep",
            "bisect-time",
            "sweep-queue-delay",
            "fault-spec",
            "sweep-env",
            "replay-fork",
            "cluster",
            "scan",
            "audit-blindspots",
            "why-failed",
            "audit-classpath",
            "bisect-tasks",
            "verify-cache",
            "verify-inputs",
            "verify-normalizers",
            "fuzz-inputs",
            "audit-relocatability",
            "diff-build-inputs",
            "suggest-task-annotations",
            "bisect-change",
            "check-history",
            "prove",
            "prove-build",
            "audit-build-syscalls",
            "snapshot-doctor",
            "jdk-fetch",
            "unleash",
            "bazel-wrap",
            "install-maven",
            "install-pytest",
            "verify-config-cache",
            "verify-ic",
            "import-failure",
            "classify-diff",
            "audit-bytecode",
            "slice-crash",
        ];
        assert_eq!(expected_subcommands.len(), 59);

        for name in expected_subcommands {
            assert!(
                top_help.contains(name),
                "top-level --help missing `{name}`:\n{top_help}"
            );
            let sub = root
                .find_subcommand_mut(name)
                .unwrap_or_else(|| panic!("missing subcommand {name}"));
            let help = sub.render_long_help().to_string();
            for section in ["Intent & Outcome:", "How It Works:", "Examples", "See Also:"] {
                assert!(
                    help.contains(section),
                    "`rewind {name} --help` missing `{section}`:\n{help}"
                );
            }
            for arg in sub.get_arguments() {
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
                        "`rewind {name} --help` option `{id}` has empty help text"
                    );
                }
            }
            if name == "diagnose" {
                for needle in ["--log", "[infra]", "[code]"] {
                    assert!(
                        help.contains(needle),
                        "`rewind diagnose --help` missing `{needle}`:\n{help}"
                    );
                }
            }
            if name == "triage" {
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
                        "`rewind triage --help` missing `{needle}`:\n{help}"
                    );
                }
            }
            if name == "py" {
                assert!(
                    help.contains("--preempt-on instruction") && !help.contains("--preempt-on opcode"),
                    "`rewind py --help` has stale `--preempt-on opcode` example:\n{help}"
                );
            }
            if name == "check" {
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
                ] {
                    assert!(
                        help.contains(needle),
                        "`rewind check --help` missing `{needle}`:\n{help}"
                    );
                }
            }
            if matches!(name, "check-build" | "prove-build") {
                assert!(
                    help.contains("--targeted"),
                    "`rewind {name} --help` missing `--targeted`:\n{help}"
                );
            }
            if name == "diff-artifacts" {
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
                        "`rewind diff-artifacts --help` missing `{needle}`:\n{help}"
                    );
                }
            }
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
}
