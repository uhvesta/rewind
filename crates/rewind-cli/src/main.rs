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
use clap::{Parser, Subcommand};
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
use rewind_cli_common::cli::{EventsArgs, LsArgs};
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

const TOP_LEVEL_LONG_ABOUT: &str = "\
Unified deterministic concurrency debugger for JVM, Gradle, and Python.

Intent & Outcome:
  Turn flaky concurrent tests, race conditions, deadlocks, virtual-clock bugs,
  test-order pollution, environment sensitivity, and non-hermetic or
  order-dependent Gradle builds into reproducible failures with localized root
  causes and verified fixes. Every command emits `next:` pointers (and `\"next\"`
  arrays with `--json`) guiding your next step.

How It Works:
  Rewind operates across three layers. Layer 0 performs passive triage (`diagnose`
  with `[infra]` vs `[code]` classification), static flakiness scanning (`scan`),
  classpath ABI auditing (`audit-classpath`), build root-cause provenance
  (`why-failed`), and latent lock-order (`--detect-lock-cycles`), data-race
  (`--detect-races`), port-leak, and static-mutation detection. Layer 1 executes
  runs under a cooperative scheduler token controlling interleavings (`pct`,
  `pct-sync`, `wakeup`, `conflict`, `starve`, `exhaustive`, `guided`, `random`,
  `all`), virtual clocks, PRNG/entropy seeds, `--shuffle-classpath`, and opt-in
  chaos modes (`--spurious-wakeups`, `--stale-reads`, `--timeout-chaos`,
  `--interrupt-chaos`), recording SHA-256-verified traces for replay, targeted
  race confirmation (`confirm`), failure clustering (`cluster`), sleep/time/env
  sweeps, and `ddmin` minimization. Layer 2 tests Gradle task ordering, build
  cache relocatability, sandboxed task inputs, and git history regressions.";

const TOP_LEVEL_AFTER_HELP: &str = "\
Investigation Workflow (follow `next:` pointers emitted by every command):
  1. diagnose      Triage failed Gradle builds, logs, or JUnit XMLs (`rewind diagnose --dir .`)
  2. repro         Reproduce & prove failures from a `capsule-v1.json`  (`rewind repro --last`)
  3. triage        Classify root cause (order/infra/harness/boundary/timing) (`rewind triage -- <target>`)
  3. check         Search deterministic schedules for a bug        (`rewind check -- <target>`)
  4. where         Inspect threads/locks/sleep at decidingStep      (`rewind where <run_id>`)
  5. why-no-repro  Diagnose why a flaky bug did not reproduce         (`rewind why-no-repro [run_id]`)
  6. replay/fork   Verify SHA-256 eventHash or branch schedule      (`rewind replay` / `rewind fork`)
     fork-sweep    Sweep fork points across `[from, to]`           (`rewind fork-sweep <run_id> --from A --to B`)

Explicit Runtime Namespaces:
  rewind jvm <check|replay|fork|fork-sweep|where|events|ls> ...
  rewind py  <check|replay|fork|fork-sweep|where|events|ls> ...

Concurrency Search, Sweeps, Confirmation & Clustering:
  rewind confirm <run_id>                     Actively confirm/refute candidate races & lock cycles
  rewind sleep-sweep -- <target>              Discover sleep/timed-wait sites and sweep 0x/2x/never
  rewind bisect-time -- <target>              Binary-search virtual clock epochs (or `--queue-delay`)
  rewind sweep-queue-delay -- <target>        Binary-search artificial executor/queue delays `[min, max]`
  rewind sweep-env -- <target>                Sweep manifest-guided TZ, locale, CPU, & listdir factors
  rewind fault-spec --from-trace <path>       Extract deterministic `rewind-fault-spec/v1` rules from trace/capsule
  rewind replay-fork --junit-xml-dir <dir>    Reconstruct CI JVM fork class order from JUnit XMLs
  rewind cluster                              Cluster failing seeds & score ordering predicates
  rewind scan [--dir .]                       Statically scan Java/Kotlin/Python for flakiness smells
  rewind audit-blindspots                     Diff manifest vs OS syscalls for native/JNI file opens

Bisection, Minimization & Diffs:
  rewind bisect-order -- <tests...>           Delta-debug test-order pollution into minimal pair
  rewind bisect-parallel -- <tests...>        Delta-debug parallel test collisions into minimal pair
  rewind minimize <run_id>                    Delta-debug failing schedule into minimal switches
  rewind diff-runs <runA> <runB>              Pinpoint first canonical divergence between two runs
  rewind diff-artifacts <pathA> <pathB>       Diff ZIP/JAR/WHL archives, files, or directories

Counterfactual Causal Proofs:
  rewind prove <run_id>                       Prove minimal 1-step schedule/factor cause (`rewind-proof/v1`)
  rewind prove --verify <proof.json>          Re-verify an existing proof (`FIXED` vs still reproducing)
  rewind prove-build -- <tasks...>            Prove minimal adjacent Gradle task swap (`PROVEN_BUILD_CAUSAL`)

Gradle Root-Cause, Classpath, Hermeticity & History:
  rewind check-build -- <tasks...>            Detect flaky Gradle task-order dependencies
  rewind why-failed                           Reconstruct causal task chain & missing producers
  rewind audit-classpath                      Audit classpath duplicates & ABI linkage errors
  rewind bisect-tasks                         Delta-debug failing vs passing Gradle task orders
  rewind verify-cache                         Verify build cache relocatability across 2 directories
  rewind verify-inputs -- <task>              Enforce task declared input allowlist in sandbox
  rewind verify-normalizers -- <tasks...>     Test input normalization sensitivity
  rewind fuzz-inputs -- <tasks...>            Fuzz task inputs (timestamps, line endings, order)
  rewind audit-relocatability                 Verify absolute-path independence across workspaces
  rewind diff-build-inputs                    Diff task cache fingerprints across builds
  rewind suggest-task-annotations             Emit Kotlin/Groovy task annotation & ordering fixes
  rewind bisect-change --good <rev> -- <cmd>  Binary-search git history in clean archive snapshots
  rewind check-history                        Walk commits checking incremental vs clean build parity
  rewind audit-build-syscalls                 Trace build syscalls against declared task inputs/outputs

Snapshots, VMs & Hermetic Toolchains:
  rewind snapshot-doctor [--criu-vm NAME]     Probe host CoW, CRIU, Lima/vfkit/Colima & Linux JDKs
  rewind jdk-fetch --vendor V --version N     Fetch or list cached hermetic GPLv2+CE OpenJDK builds

Installers:
  rewind install-gradle [--always-on]         Extract Gradle JARs & optionally enable always-on init.d profiling
  rewind install-skills [--target all|...]    Interactive terminal-only plugin & skill installer
  rewind uninstall-plugin [--target all|...]  Interactive terminal-only plugin uninstaller

Examples:
  rewind diagnose --dir . --log build.log
  rewind check --strategy exhaustive --max-preemptions 2 -- tests/test_counter.py::test_counter_buggy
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
    /// Triage failed Gradle builds, console logs, or JUnit XML results into next commands.
    #[command(
        long_about = "\
Intent & Outcome:
  Triage failed Gradle builds, build console logs (`--log`), or JUnit XML test
  suites into deduplicated task and test failures, `[infra]` vs `[code]`
  failure classifications with remediations, truncated stack traces, and
  actionable `next:` pointers (`rewind check`, `rewind check-build`,
  `rewind audit-classpath`, `rewind why-failed`).

How It Works:
  Performs Layer 0 passive analysis by reading `build/reports/rewind/failure-report.json`
  (written by `dev.rewind.diagnose` when applied), scanning `**/build/test-results/**/TEST-*.xml`,
  and optionally parsing `--log <PATH>` against known Gradle/JVM infrastructure and
  code failure signatures without re-running tasks.",
        after_help = "\
Examples:
  rewind diagnose
  rewind diagnose --dir examples/jvm-gradle-project --log build.log
  rewind diagnose --report build/reports/rewind/failure-report.json --max-stack-frames 25 --json"
    )]
    Diagnose(DiagnoseArgs),

    /// Reproduce, triage, prove, and localize failures from a `capsule-v1.json` snapshot.
    #[command(
        long_about = "\
Intent & Outcome:
  Reproduce a failed Gradle build or test from a captured `capsule-v1.json`
  (`rewind-capsule/v1`) across environment validation, infrastructure signature
  classification, uninstrumented reruns, test-order probes, sketch-guided schedule
  search, counterfactual causal proof (`rewind-proof/v1`), and ranked source-range
  localization (`culpritRanges`) with `next:` pointers.

How It Works:
  Loads `<CAPSULE_PATH>` (or discovers the newest `build/reports/rewind/capsule-v1.json`
  under `--dir` with `--last`), compares OS/JDK/CPU/classpath hashes against the
  local environment, classifies infrastructure/environment signatures, reruns the
  exact JVM launch uninstrumented (`ConsoleLauncher`, `JUnitCore`, or `./gradlew`),
  probes order sensitivity via `triage`, executes `SyncSketchV1`-guided schedule
  search up to `--seeds`, and drives `prove_auto` to separate `[PROVEN]` from
  `[candidate]` culprit ranges.",
        after_help = "\
Examples:
  rewind repro --last
  rewind repro build/reports/rewind/capsule-v1.json --seeds 200 --json
  rewind repro --last --dir examples/jvm-gradle-project --jobs 4"
    )]
    Repro(ReproArgs),

    /// Classify a flaky/failing test, run ID, or log into an actionable root-cause bucket.
    #[command(
        long_about = "\
Intent & Outcome:
  Quickly classify why a test or run failed (`order_dependency`, `infrastructure`,
  `harness_error`, `outside_managed_boundary`, `concurrency_or_timing`, or
  `deterministic_failure`) and emit concrete `next:` commands without wasting
  dozens of schedule seeds on the wrong layer.

How It Works:
  Inspects an existing stored run (`--run-id`), parses an offline build/test log
  (`--log`), or executes bounded live probes (isolated baseline, optional `--suite`
  comparison, and `--order-seeds` probes) under Rewind's cooperative scheduler,
  checking harness health, managed boundary coverage (`steps == 0` /
  `unmanaged_threads_observed`), log signatures, and prior run history.",
        after_help = "\
Examples:
  rewind triage -- tests/test_counter.py::test_counter_buggy
  rewind triage --suite tests/test_suite.py -- tests/test_suite.py::test_victim
  rewind triage --run-id a1b2c3d4 --json
  rewind triage --log build.log --json"
    )]
    Triage(TriageArgs),

    /// Search deterministic schedules (`pct`/`pct-sync`/`wakeup`/`conflict`/`starve`/`exhaustive`/`guided`/`random`/`all`) and localize decidingStep.
    #[command(
        long_about = "\
Intent & Outcome:
  Search deterministic thread schedules across multiple seeds or bounded-preemption
  exhaustive/coverage-guided strategies to reproduce intermittent concurrency,
  timing, classpath, or ordering bugs, clustering failures and recording failing
  `run_id`s, `decidingStep` (or `decidingRange`), and `next:` pointers to
  `rewind where`, `rewind confirm`, and `rewind cluster`.

How It Works:
  Runs threads under a single cooperative scheduler token using `pct`, `pct-sync`,
  `wakeup`, `conflict`, `starve`, `exhaustive` (`--strategy exhaustive --max-preemptions K`
  BFS trace-forking with equivalence and preemption-bound pruning), `guided`
  (`--strategy guided` happens-before causal-edge corpus feedback), `random`, or
  `all` (deterministic portfolio cycling `pct`, `wakeup`, `pct-sync`, `conflict`,
  `starve` with seed-0 `pctHorizon` and `conflictSites` calibration). Supports
  virtual clocks, `--shuffle-classpath`, Layer 0 passive detectors (`--detect-lock-cycles`
  Goodlock, `--detect-races` lockset, `--detect-port-leaks`, `--check-static-mutation`,
  `--detect-check-then-act`), and chaos perturbations (`--spurious-wakeups`,
  `--stale-reads`, `--timeout-chaos`, `--interrupt-chaos`, `--cancel-chaos`,
  `--clock-chaos`). When failing runs occur, automatically runs failure clustering
  and ordering-predicate correlation (`clustering`). Use `--all-deterministic` to
  enable the deterministic strategy portfolio plus all zero-false-positive detectors.",
        after_help = "\
Examples:
  rewind check --seeds 50 -- tests/test_counter.py::test_counter_buggy
  rewind check --strategy all --seeds 50 -- tests/test_counter.py::test_counter_buggy
  rewind check --strategy exhaustive --max-preemptions 2 -- tests/test_counter.py::test_counter_buggy
  rewind check --strategy guided --seeds 40 -- tests/test_counter.py::test_counter_buggy
  rewind check --all-deterministic --shuffle-classpath --seeds 50 -- com.example.MyTest#myTest
  rewind check --runtime jvm --cp build/classes/java/test --junit --seeds 50 -- com.example.MyTest#myTest"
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

    /// Explain why a flaky bug did not reproduce across 7 control-plane diagnostics.
    #[command(
        long_about = "\
Intent & Outcome:
  Explain why a flaky bug failed to reproduce across 7 control-plane diagnostics
  (`target_executed`, `threads`, `callbacks`, `external_boundaries`, `clock`,
  `environment`, and `schedule_diversity`), optionally comparing against a
  captured `--capsule` JSON snapshot and emitting concrete `next:` commands.

How It Works:
  Inspects a single stored run (`[RUN_ID]`) or batch of runs filtered by
  `--target` in the resolved store, checking whether the target ran, whether
  threads/callbacks/I/O or virtual clocks escaped Rewind's managed boundary,
  whether capsule OS/JDK/classpath/CPU metadata matches, and how many valid
  distinct schedules were explored.",
        after_help = "\
Examples:
  rewind why-no-repro
  rewind why-no-repro a1b2c3d4 --capsule ci-capsule.json --json
  rewind why-no-repro --target tests/test_app.py::test_fn"
    )]
    WhyNoRepro(WhyNoReproArgs),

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
  to classify non-reproducible differences (`entry_order`, `timestamp`,
  `permissions`, `embedded_absolute_path`, `embedded_hostname_or_user`,
  `reordered_lines`, `lambda_numbering`, `content_diff`), attribute differing
  entries to Gradle tasks via `--writers`, and emit deterministic remediations
  and `next:` pointers.

How It Works:
  Parses ZIP/JAR/WHL central directories and inflates entries in pure Rust (or walks
  files/directories), comparing entry order, DOS timestamps, Unix permissions,
  uncompressed SHA-256 digests, and content patterns (`Properties.store()` date
  comments, `$$Lambda$N` numbering, reordered lines, embedded paths/hostnames),
  optionally joining against `--writers` (`artifactWriters`, `task-io-manifest.json`,
  or `hermeticity-report.json`) up to `--max-entries`.",
        after_help = "\
Examples:
  rewind diff-artifacts build/libs/a.jar build/libs/b.jar
  rewind diff-artifacts dist/a.jar dist/b.jar --writers build/reports/rewind/task-io-manifest.json
  rewind diff-artifacts dist/run1 dist/run2 --max-entries 100 --json"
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
  `~/.rewind` (or `--dir`) for local or external Gradle builds, and optionally
  install or uninstall the always-on failure-capsule profiler under
  `<GRADLE_USER_HOME>/init.d/`.

How It Works:
  Unpacks compile-time-embedded JAR artifacts and `rewind-init.gradle.kts`,
  `rewind-profile-init.gradle.kts`, and `rewind-diagnose-init.gradle.kts` into
  `<dir>/lib/` and `<dir>/gradle/`. With `--always-on`, writes
  `<gradle-user-home>/init.d/rewind-profile-init.gradle.kts` configured for
  `--profile-tier` (`tier0`, `tier1`, `tier2`; override per build with
  `-Prewind.profile=off` or `REWIND_PROFILE=off`). With `--uninstall`, cleanly
  removes only Rewind's `init.d` script while leaving user scripts untouched.",
        after_help = "\
Examples:
  rewind install-gradle
  rewind install-gradle --always-on --profile-tier tier1
  rewind install-gradle --uninstall
  rewind install-gradle --dir /opt/rewind
  ./gradlew rewindCheck -I ~/.rewind/gradle/rewind-init.gradle.kts"
    )]
    InstallGradle(InstallGradleArgs),

    /// Actively confirm or refute candidate races and lock cycles extracted from a run.
    #[command(
        long_about = "\nIntent & Outcome:\n  Actively confirm or refute candidate data races and lock-order inversions found in\n  a recorded run, distinguishing true concurrency bugs (`confirmed`) from benign\n  patterns (`benign`) with concrete failing `run_id`s and `next:` pointers.\n\nHow It Works:\n  Inspects the parent run's `events.jsonl` for conflicting `MEM_READ`/`MEM_WRITE`\n  accesses and nested lock-order cycles, then executes targeted schedule forks at\n  each candidate's step for up to `--attempts` probes across both `(A before B)`\n  and `(B before A)` thread orderings.",
        after_help = "\nExamples:\n  rewind confirm a1b2c3d4\n  rewind confirm a1b2c3d4 --attempts 20 --json\n  rewind confirm a1b2c3d4 --runtime jvm --cp build/classes/java/test"
    )]
    Confirm(ConfirmArgs),

    /// Discover sleep/timed-wait sites and fork schedules under 0x, 2x, and never scaling.
    #[command(
        long_about = "\nIntent & Outcome:\n  Identify tests whose pass/fail outcome depends on `Thread.sleep` / `time.sleep` or\n  timed-wait durations, reporting exact `flipping_sites` and retaining failing\n  fork `run_id`s with `next:` pointers.\n\nHow It Works:\n  Runs a baseline execution, extracts unique sleep and timed-wait sites from\n  `events.jsonl`, and forks each site under `0x` (zero sleep), `2x` (doubled\n  virtual delay), and `never` (`--timeout-chaos` expiration) to detect timing\n  sensitivity deterministically.",
        after_help = "\nExamples:\n  rewind sleep-sweep -- tests/test_timing.py::test_wait\n  rewind sleep-sweep --runtime jvm --cp build/classes/java/test --junit -- com.example.SleepTest#flaky\n  rewind sleep-sweep --json -- tests/test_timing.py::test_wait"
    )]
    SleepSweep(SleepSweepArgs),

    /// Binary-search virtual-clock timestamps `[from-epoch, to-epoch]` or `--queue-delay` thresholds.
    #[command(
        long_about = "\nIntent & Outcome:\n  Pinpoint exact UTC timestamp boundaries where date/clock-dependent tests flip\n  between passing and failing (such as certificate expiry, DST transitions, leap\n  days, or Y2038), or pass `--queue-delay` to binary-search artificial\n  executor/queue dispatch delays, emitting `last_pass`, `first_fail`, and `next:` pointers.\n\nHow It Works:\n  Evaluates the target under controlled virtual epochs at `--from-epoch` and\n  `--to-epoch`, optionally probes canonical edge-case presets (`--probe-presets`:\n  `midnight`, `leap_day`, `y2038`, `dst`), and binary-searches the transition\n  interval down to `--tolerance-ms` while cleaning up passing runs. With\n  `--queue-delay` (or `--queue-delay-min-ms` / `--queue-delay-max-ms`), delegates\n  to queue-delay binary search.",
        after_help = "\nExamples:\n  rewind bisect-time --from-epoch 2024-01-01 --to-epoch 2030-01-01 -- tests/test_cert.py::test_expiry\n  rewind bisect-time --probe-presets --json -- com.example.ClockTest#testMidnight\n  rewind bisect-time --queue-delay --queue-delay-max-ms 2000 -- com.example.AsyncTest#race"
    )]
    BisectTime(BisectTimeArgs),

    /// Binary-search artificial executor/queue dispatch delays `[min_ms, max_ms]` to expose async timing races.
    #[command(
        visible_alias = "queue-delay-sweep",
        long_about = "\nIntent & Outcome:\n  Pinpoint the smallest artificial executor/queue dispatch delay threshold in\n  milliseconds where an async/callback test flips between passing and failing,\n  retaining the failing run and emitting `next:` pointers to `rewind where` and\n  `rewind check --queue-delay-max-ms`.\n\nHow It Works:\n  Probes `--queue-delay-min-ms` (default 0) and `--queue-delay-max-ms` (default\n  5000) via `REWIND_QUEUE_DELAY_MAX_MS`, then binary-searches the transition\n  interval down to `--tolerance-ms` (default 1ms) while cleaning up passing runs.",
        after_help = "\nExamples:\n  rewind sweep-queue-delay -- tests/test_async.py::test_race\n  rewind sweep-queue-delay --queue-delay-min-ms 0 --queue-delay-max-ms 2000 --json -- com.example.AsyncTest#race\n  rewind queue-delay-sweep --tolerance-ms 5 -- com.example.AsyncTest#race"
    )]
    SweepQueueDelay(QueueDelaySweepArgs),

    /// Extract deterministic `rewind-fault-spec/v1` network/RPC fault rules from traces or capsules.
    #[command(
        long_about = "\nIntent & Outcome:\n  Turn raw stack traces/logs (`--from-trace`) or Gradle failure capsules\n  (`--from-capsule`) into deterministic `rewind-fault-spec/v1` rules (`http`,\n  `grpc`, `socket`) ready to replay with `rewind check --fault-spec`.\n\nHow It Works:\n  Parses exception chains, HTTP/gRPC status codes, stream resets, timeouts, and\n  URL/authority/method targets from `--from-trace` (file or `-` for stdin) and/or\n  `--from-capsule`, deduplicates rules, optionally writes JSON to `--out`, and\n  emits `next:` pointers to `rewind check --fault-spec`.",
        after_help = "\nExamples:\n  rewind fault-spec --from-trace failure.log --out fault-spec.json\n  rewind fault-spec --from-capsule build/reports/rewind/capsule-v1.json --json\n  cat failure.log | rewind fault-spec --from-trace -"
    )]
    FaultSpec(FaultSpecArgs),

    /// Sweep environment factors (`TZ`, `LC_ALL`, virtual CPUs, empty HOME/PATH, listdir order).
    #[command(
        long_about = "\nIntent & Outcome:\n  Uncover environment-dependent test flakiness (timezone assumptions, Turkish-I\n  locale folding, single-CPU vs multi-CPU scheduling, missing `HOME`/`PATH`, or\n  filesystem `listdir` ordering) and report flipping factors with `next:` pointers.\n\nHow It Works:\n  Executes a baseline run and inspects its recorded `manifest.json` (or `--manifest`)\n  to select relevant environment factors (or all standard factors with `--all-factors`),\n  re-running the target with isolated overrides and retaining runs that flip outcome.",
        after_help = "\nExamples:\n  rewind sweep-env -- tests/test_locale.py::test_upper\n  rewind sweep-env --all-factors --json -- tests/test_env.py::test_tz\n  rewind sweep-env --manifest .rewind-rt/runs/a1b2c3d4/manifest.json -- com.example.EnvTest"
    )]
    SweepEnv(SweepEnvArgs),

    /// Reconstruct CI single-fork JVM test execution order from JUnit `TEST-*.xml` timestamps.
    #[command(
        long_about = "\nIntent & Outcome:\n  Reproduce CI test-order pollution across test classes by reconstructing the exact\n  execution sequence on a single JVM worker from JUnit XML reports, and either\n  print/export the plan (`--dry-run`) or execute it under Rewind (`rewind bisect-order`\n  ready).\n\nHow It Works:\n  Parses `TEST-*.xml` timestamps, durations, and `hostname` attributes inside\n  `--junit-xml-dir`, selects the worker host (preferring `--hostname` or the\n  host containing failures), sorts test classes chronologically, and optionally\n  launches a single deterministic JVM run.",
        after_help = "\nExamples:\n  rewind replay-fork --junit-xml-dir build/test-results/test --dry-run\n  rewind replay-fork --junit-xml-dir build/test-results/test --dry-run --json\n  rewind replay-fork --junit-xml-dir build/test-results/test --hostname ci-node-2 --cp build/classes/java/test"
    )]
    ReplayFork(ReplayForkArgs),

    /// Cluster failing runs by normalized stack signature and score causal ordering predicates.
    #[command(
        long_about = "\nIntent & Outcome:\n  Group multiple failing runs into distinct bug clusters (deduplicated by exception\n  type, normalized top stack frames, and deciding location) and rank event-site\n  orderings `(site_a before site_b)` most strongly correlated with failure.\n\nHow It Works:\n  Scans recorded runs across Rewind stores (filtered by `--store`, `--target`,\n  `--run-id`, and `--limit`), normalizes addresses and line numbers out of stack\n  frames to group distinct root causes, and computes conditional failure-rate\n  deltas `P(fail | A<B) - P(fail | B<A)` across event traces.",
        after_help = "\nExamples:\n  rewind cluster\n  rewind cluster --target CounterTest --limit 200 --json\n  rewind cluster --run-id fail_a --run-id fail_b --run-id pass_a"
    )]
    Cluster(ClusterArgs),

    /// Statically scan Java, Kotlin, and Python files for common flakiness smells.
    #[command(
        long_about = "\nIntent & Outcome:\n  Perform a fast zero-execution static scan over Java, Kotlin, and Python source\n  trees to rank common flakiness patterns (`sleep`, unseeded `Random`, mutable\n  static state, wall-clock calls, hardcoded ports/paths, etc.) with file/line\n  locations and `next:` pointers to `rewind check`.\n\nHow It Works:\n  Walks `--dir` deterministically across `.java`, `.kt`, `.kts`, and `.py` files,\n  matches curated line-level AST/regex heuristics, ranks findings by severity up\n  to `--limit`, and infers candidate test targets for immediate verification.",
        after_help = "\nExamples:\n  rewind scan\n  rewind scan --dir src/test --limit 25\n  rewind scan --dir . --json"
    )]
    Scan(ScanArgs),

    /// Diff recorded input manifest against OS-level syscall opens to find native/JNI blind spots.
    #[command(
        long_about = "\nIntent & Outcome:\n  Detect files opened by native code, JNI libraries, or subprocesses that bypassed\n  Rewind's JVM/Python filesystem hooks (`unobserved_native_opens`), reporting\n  manifest coverage percentage and `next:` pointers.\n\nHow It Works:\n  Compares a recorded `manifest.json` against either an offline `--syscall-log`\n  (`strace`, `dtruss`, `fs_usage`, or path list) or a live traced execution of\n  `<TARGET>`, filtering runtime system libraries unless `--include-runtime-libs`\n  is set.",
        after_help = "\nExamples:\n  rewind audit-blindspots --manifest manifest.json --syscall-log strace.log\n  rewind audit-blindspots --manifest manifest.json --syscall-log strace.log --project-root . --json\n  rewind audit-blindspots -- tests/test_native.py::test_ffi"
    )]
    AuditBlindspots(AuditBlindspotsArgs),

    /// Reconstruct causal Gradle task chain, missing producers, and failure signatures.
    #[command(
        long_about = "\nIntent & Outcome:\n  Explain why a Gradle build failed by combining failure reports, cache fingerprint\n  diffs, hermeticity reports, task I/O manifests, and log signatures into an\n  upstream causal chain, missing `dependsOn`/`mustRunAfter` producer hints, and\n  actionable Kotlin/Groovy fixes.\n\nHow It Works:\n  Reads `build/reports/rewind/` artifacts (`failure-report.json`,\n  `cache-fingerprints.json`, `cache-fingerprints.prev.json`, `hermeticity-report.json`,\n  `task-io-manifest.json`) plus optional `--log <PATH>`, reconstructs topological\n  task execution order, identifies the first changed upstream task, and matches\n  consumer missing-file errors to producer outputs.",
        after_help = "\nExamples:\n  rewind why-failed --dir .\n  rewind why-failed --dir examples/jvm-gradle-project --log build.log\n  rewind why-failed --dir . --json"
    )]
    WhyFailed(WhyFailedArgs),

    /// Audit JVM classpath jars/directories for duplicate classes and ABI linkage errors.
    #[command(
        long_about = "\nIntent & Outcome:\n  Diagnose `NoSuchMethodError`, `NoSuchFieldError`, `ClassNotFoundException`,\n  `NoClassDefFoundError`, and shadowed classes/resources across a JVM classpath\n  by parsing `.class` binaries directly and pinpointing which JAR won vs. which\n  was shadowed.\n\nHow It Works:\n  Discovers project classpath entries (or parses `--cp`), indexes `.class` and\n  resource entries across directories and JAR/ZIP archives in classpath order,\n  parses constant pools and member descriptors in pure Rust, detects byte-level\n  duplicates and ABI member diffs, and resolves `--symbol` / `--error` queries.",
        after_help = "\nExamples:\n  rewind audit-classpath --cp lib/a.jar:lib/b.jar --error \"NoSuchMethodError: com.example.Helper.run\"\n  rewind audit-classpath --dir . --symbol \"com.example.Helper#run\" --json\n  rewind audit-classpath --cp build/libs/a.jar:build/libs/b.jar"
    )]
    AuditClasspath(AuditClasspathArgs),

    /// Delta-debug failing vs passing Gradle task execution orders into minimal conflicting pair.
    #[command(
        long_about = "\nIntent & Outcome:\n  Isolate the minimal conflicting Gradle task pair `(earlier_in_pass, later_in_pass)`\n  responsible for an order-dependent build failure or nondeterministic `--output-file`\n  hash without manual guesswork.\n\nHow It Works:\n  Takes `--passing-order` and `--failing-order` (or discovers them via randomized\n  seeds), performs binary/ddmin transition search over intermediate valid task\n  permutations via `./gradlew` up to `--max-runs`, and reports the adjacent swap\n  that flips pass/fail or output digest.",
        after_help = "\nExamples:\n  rewind bisect-tasks --dir . --passing-order :a:gen,:b:use --failing-order :b:use,:a:gen\n  rewind bisect-tasks --dir . --seeds 10 --output-file build/libs/app.jar -- :a:gen :b:use\n  rewind bisect-tasks --dir . --json"
    )]
    BisectTasks(BisectTasksArgs),

    /// Verify Gradle build cache relocatability across two distinct workspace directories.
    #[command(
        long_about = "\nIntent & Outcome:\n  Prove whether Gradle task outputs are safely relocatable across workspace paths\n  (`relocatable=true`) or polluted by embedded absolute paths (`embedded_absolute_path`)\n  or nondeterministic bytes, emitting `next:` pointers to fix caching bugs.\n\nHow It Works:\n  Populates a local build cache from workspace A, runs `./gradlew --build-cache` in\n  a differently named workspace B, verifies `FROM-CACHE` hits, and diffs produced\n  `--output-path` artifacts byte-for-byte with category classification.",
        after_help = "\nExamples:\n  rewind verify-cache --dir . -- assemble\n  rewind verify-cache --dir . --output-path build/libs/app.jar --json -- build\n  rewind verify-cache --dir examples/jvm-gradle-project -- build"
    )]
    VerifyCache(VerifyCacheArgs),

    /// Verify a Gradle task's declared inputs in an isolated allowlist sandbox.
    #[command(
        long_about = "\nIntent & Outcome:\n  Catch undeclared Gradle task inputs (hidden files read from the project tree that\n  invalidate incremental builds or cache keys silently) by running the task inside\n  an isolated sandbox containing only declared inputs and scaffolding.\n\nHow It Works:\n  Reads declared inputs from `cache-fingerprints.json` or `task-io-manifest.json`\n  (or `--fingerprints`), constructs an isolated allowlist workspace via `--sandbox`\n  (`auto`, `symlink`, `sandbox-exec`, or `bwrap`), runs the target `<TASK>`, and\n  maps any missing-file error back to project paths with suggested `@InputFile` fixes.",
        after_help = "\nExamples:\n  rewind verify-inputs --dir . -- :compileJava\n  rewind verify-inputs --dir . --sandbox symlink --allow gradle.properties -- :processResources\n  rewind verify-inputs --dir . --json -- :genDocs"
    )]
    VerifyInputs(VerifyInputsArgs),

    /// Test Gradle task input normalization sensitivity (CRLF, whitespace, comments, ordering).
    #[command(
        long_about = "\nIntent & Outcome:\n  Verify whether Gradle task inputs and outputs properly ignore inconsequential\n  input mutations (line endings, trailing whitespace, comment edits, property order)\n  without spurious cache misses or output diffs.\n\nHow It Works:\n  Applies deterministic no-op/formatting mutations to `--input` files in isolated\n  copies, invokes Gradle tasks across baseline and mutated workspaces, and diffs\n  `--output-path` artifacts to verify output stability.",
        after_help = "\nExamples:\n  rewind verify-normalizers --dir . --input src/main/resources/app.properties -- processResources\n  rewind verify-normalizers --dir . --input config.txt --output-path build/libs/app.jar --json -- build"
    )]
    VerifyNormalizers(VerifyNormalizersArgs),

    /// Fuzz Gradle task inputs (timestamps, line endings, entry order, metadata) for determinism.
    #[command(
        long_about = "\nIntent & Outcome:\n  Fuzz declared or explicit task inputs over `--iterations` seeded perturbations to\n  expose input-order sensitivity, timestamp leakage, or locale/encoding fragility\n  in Gradle build outputs.\n\nHow It Works:\n  Mutates `--input` files across `--iterations` deterministic mutations seeded by\n  `--seed`, runs the Gradle `<TASKS>`, and compares `--output-path` digests and\n  artifact diff categories against the baseline.",
        after_help = "\nExamples:\n  rewind fuzz-inputs --dir . --input src/main/resources/data.json --iterations 5 -- assemble\n  rewind fuzz-inputs --dir . --seed 42 --output-path build/libs/app.jar --json -- build"
    )]
    FuzzInputs(FuzzInputsArgs),

    /// Audit Gradle outputs for absolute-path leakage across two different workspace roots.
    #[command(
        long_about = "\nIntent & Outcome:\n  Detect whether Gradle build outputs embed absolute workspace paths, hostnames, or\n  machine-specific metadata that break build relocatability across developer machines\n  and CI runners.\n\nHow It Works:\n  Builds `<TASKS>` cleanly in two temporary workspaces with distinct absolute paths\n  and compares `--output-path` artifacts using Rewind's artifact diff classifier to\n  flag `embedded_absolute_path` and other non-relocatable entries.",
        after_help = "\nExamples:\n  rewind audit-relocatability --dir . -- assemble\n  rewind audit-relocatability --dir . --output-path build/libs/app.jar --json -- build"
    )]
    AuditRelocatability(AuditRelocatabilityArgs),

    /// Diff Gradle task cache fingerprints between previous and current builds.
    #[command(
        long_about = "\nIntent & Outcome:\n  Pinpoint exactly which input file, input property, dependency hash, or absolute\n  path leak invalidated a Gradle task's build cache key between two runs.\n\nHow It Works:\n  Compares `--baseline` (default `build/reports/rewind/cache-fingerprints.prev.json`)\n  against `--current` (default `build/reports/rewind/cache-fingerprints.json`),\n  classifying changed files, changed properties, dependency diffs, and absolute\n  path leaks per task.",
        after_help = "\nExamples:\n  rewind diff-build-inputs --dir .\n  rewind diff-build-inputs --baseline prev.json --current curr.json --json\n  rewind diff-build-inputs --dir examples/jvm-gradle-project"
    )]
    DiffBuildInputs(DiffBuildInputsArgs),

    /// Emit concrete Kotlin & Groovy Gradle task annotations and ordering fixes from reports.
    #[command(
        long_about = "\nIntent & Outcome:\n  Generate copy-pasteable Kotlin DSL and Groovy DSL Gradle build script fixes\n  (`@PathSensitive`, `@InputFiles`, `@OutputDirectory`, `mustRunAfter`,\n  `@CacheableTask`) directly from Rewind diagnostic reports.\n\nHow It Works:\n  Inspects `hermeticity-report.json` and `cache-fingerprints.json` (or `--hermeticity`\n  / `--fingerprints`), deduplicates detected anti-patterns (absolute path leaks,\n  undeclared outputs, task overlaps, order-dependent pairs, rerun cache misses),\n  and formats both Kotlin and Groovy snippets.",
        after_help = "\nExamples:\n  rewind suggest-task-annotations --dir .\n  rewind suggest-task-annotations --hermeticity hermeticity-report.json --fingerprints cache-fingerprints.json\n  rewind suggest-task-annotations --dir . --json"
    )]
    SuggestTaskAnnotations(SuggestTaskAnnotationsArgs),

    /// Binary-search git commit history `[good..bad]` using clean `git archive` snapshots.
    #[command(
        long_about = "\nIntent & Outcome:\n  Find the exact first bad git commit that introduced a build or test regression\n  without mutating the current working tree, reporting `first_bad_commit`,\n  `last_good_commit`, changed files, and `next:` pointers.\n\nHow It Works:\n  Resolves the linear first-parent commit list between `--good` and `--bad` (default\n  `HEAD`), binary-searches commits by extracting each revision via `git archive`\n  into an isolated temporary directory and running `<COMMAND>`.",
        after_help = "\nExamples:\n  rewind bisect-change --good v1.0.0 --bad HEAD -- ./gradlew test\n  rewind bisect-change --dir . --good HEAD~10 --json -- sh -c 'cargo test'\n  rewind bisect-change --good abc1234 -- ./check.sh"
    )]
    BisectChange(BisectChangeArgs),

    /// Walk recent git commits comparing incremental vs clean Gradle build outputs.
    #[command(
        long_about = "\nIntent & Outcome:\n  Detect stale incremental build state or cache poisoning across a sequence of git\n  commits by checking whether incremental builds match clean builds at every commit.\n\nHow It Works:\n  Walks the last `--commits` revisions ending at `--rev`, builds `<TASKS>`\n  incrementally across commits in a persistent workspace while comparing exit\n  codes and `--output-path` artifact digests against clean builds in a fresh\n  workspace at each step.",
        after_help = "\nExamples:\n  rewind check-history --dir . --commits 5 -- assemble\n  rewind check-history --dir . --rev main --commits 8 --output-path build/libs/app.jar --json -- build"
    )]
    CheckHistory(CheckHistoryArgs),

    /// Construct or verify a counterfactual causal proof (`rewind-proof/v1`) for a failing run.
    #[command(
        long_about = "\nIntent & Outcome:\n  Construct a machine-verifiable 1-step counterfactual causal proof (`rewind-proof/v1`)\n  pinpointing the exact scheduling decision (`PROVEN_CAUSAL`), perturbation flag\n  (`PROVEN_PERTURBATION_CAUSAL`), or environment/input factor (`PROVEN_INPUT_CAUSAL`)\n  that is both necessary and sufficient for a failure—or re-verify an existing\n  `proof.json` (`--verify`) to confirm the bug is `FIXED`.\n\nHow It Works:\n  Uses `--mode` (`auto`, `schedule`, `perturbation`, `env`) to search branch points\n  from `branch_points.json` or trace reconstruction, forks passing/failing twin\n  runs with identical prefixes up to the pivot step, verifies SHA-256 `eventHash`\n  replay parity, and persists `proof.json` with `next:` pointers. With `--verify`,\n  re-executes the passing/failing counterfactuals against current code or build.",
        after_help = "\nExamples:\n  rewind prove a1b2c3d4 --json\n  rewind prove a1b2c3d4 --mode perturbation --max-probes 32\n  rewind prove --verify .rewind-rt/runs/a1b2c3d4/proof.json --json"
    )]
    Prove(ProveArgs),

    /// Prove the minimal adjacent Gradle task swap causing a build failure or output diff.
    #[command(
        long_about = "\nIntent & Outcome:\n  Isolate and verify a single adjacent Gradle task swap `(TaskA, TaskB)` that is\n  necessary and sufficient to flip a build between passing and failing (or\n  divergent `--output-file` SHA-256 hashes), emitting `PROVEN_BUILD_CAUSAL`,\n  copy-pasteable Kotlin/Groovy `mustRunAfter` fixes, and `proof.json`.\n\nHow It Works:\n  Takes `--passing-order` and `--failing-order` (or discovers them via\n  `check-build` across `--seeds`), bisects intermediate permutations against\n  `./gradlew` up to `--max-probes` until an adjacent swap isolates the conflict,\n  and writes a `rewind-proof/v1` artifact re-verifiable via `rewind prove --verify`.",
        after_help = "\nExamples:\n  rewind prove-build --dir . --passing-order :a,:b,:c --failing-order :c,:b,:a --json\n  rewind prove-build --dir examples/jvm-gradle-project --seeds 10 -- :sub-a:gen :sub-b:use\n  rewind prove-build --dir . --output-file build/libs/app.jar --out proof.json -- assemble"
    )]
    ProveBuild(ProveBuildArgs),

    /// Audit Gradle build filesystem syscalls against declared task inputs and outputs.
    #[command(
        long_about = "\nIntent & Outcome:\n  Detect undeclared file reads (`openat` read-only) and undeclared writes/\n  mutations (`openat` write, `rename`, `unlink`) performed during a Gradle build\n  that invalidate incremental builds or cache keys, returning exit code 1 with\n  concrete `@InputFile` / `@OutputFile` fix suggestions and `next:` pointers.\n\nHow It Works:\n  Loads declared task inputs and outputs from `cache-fingerprints.json` or\n  `task-io-manifest.json` (or `--fingerprints`) and compares them against\n  either an offline `--syscall-log` (`strace`, `dtruss`, or JSON trace) or a live\n  `strace` run executed natively on Linux or inside a bridged Linux `--vm`.",
        after_help = "\nExamples:\n  rewind audit-build-syscalls --dir . --syscall-log strace.log --json\n  rewind audit-build-syscalls --dir . --vm --criu-vm rewind-linux -- :compileJava\n  rewind audit-build-syscalls --dir . --fingerprints build/reports/rewind/cache-fingerprints.json -- build"
    )]
    AuditBuildSyscalls(AuditBuildSyscallsArgs),

    /// Probe host CoW filesystem, CRIU, open-source VM runtimes, and cached Linux JDKs.
    #[command(
        long_about = "\nIntent & Outcome:\n  Diagnose host readiness for keypoint snapshotting (`turbo`, `criu`, `vm`),\n  verify that zero proprietary runtimes are required, report copy-on-write FS\n  and Linux JDK availability, and emit recommended flags and `next:` commands.\n\nHow It Works:\n  Probes host OS/arch, APFS/reflink CoW support, `criu`, `limactl`, Apple\n  `container`, `vfkit`, `firecracker`, and `colima`, inspects Lima instances\n  (preferring `--criu-vm` when provided), and scans `REWIND_TOOLCHAINS_DIR` for\n  cached Linux JDK toolchains.",
        after_help = "\nExamples:\n  rewind snapshot-doctor\n  rewind snapshot-doctor --criu-vm rewind-criu --json\n  rewind snapshot-doctor --json"
    )]
    SnapshotDoctor(SnapshotDoctorArgs),

    /// Fetch or list cached hermetic GPLv2+CE OpenJDK toolchains (`temurin`, `zulu`, `zulu-crac`, `microsoft`, `corretto`, `openjdk`).
    #[command(
        long_about = "\nIntent & Outcome:\n  Download, SHA-256 verify, and cache hermetic GPLv2+CE OpenJDK toolchains\n  across major versions (`8`, `11`, `17`, `19`, `21`, `25`), macOS/Linux, and\n  arm64/x64—or list cached toolchains and the full compatibility matrix with\n  `--list`—so `--jdk-vendor` and `--jdk-version` run deterministically offline.\n\nHow It Works:\n  With `--list`, scans `REWIND_TOOLCHAINS_DIR` (or `~/.rewind/toolchains`) and\n  renders cached entries plus the vendor/version/OS/arch matrix. Otherwise\n  validates `--vendor` and `--version`, fetches and verifies the archive into\n  the toolchain cache, writes its manifest, and emits `next:` pointers.",
        after_help = "\nExamples:\n  rewind jdk-fetch --list --json\n  rewind jdk-fetch --vendor temurin --version 21\n  rewind jdk-fetch --vendor zulu-crac --version 21 --os linux --arch arm64 --json"
    )]
    JdkFetch(JdkFetchArgs),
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

        // Verify all 49 subcommands and key flags parse cleanly.
        let parse_cases: &[(&[&str], fn(&RewindCommand) -> bool)] = &[
            (&["rewind", "diagnose", "--dir", ".", "--log", "build.log"], |c| matches!(c, RewindCommand::Diagnose(_))),
            (&["rewind", "repro", "--last", "--dir", ".", "--seeds", "50", "--json"], |c| matches!(c, RewindCommand::Repro(_))),
            (&["rewind", "triage", "--log", "build.log", "--json"], |c| matches!(c, RewindCommand::Triage(_))),
            (&["rewind", "check", "--strategy", "exhaustive", "--max-preemptions", "2", "--", "t.py"], |c| matches!(c, RewindCommand::Check(_))),
            (&["rewind", "where", "abcd1234"], |c| matches!(c, RewindCommand::Where(_))),
            (&["rewind", "why-no-repro", "abcd1234", "--capsule", "c.json", "--json"], |c| matches!(c, RewindCommand::WhyNoRepro(_))),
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
        ];
        assert_eq!(parse_cases.len(), 49);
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
            "repro",
            "triage",
            "why-no-repro",
            "starve",
            "--spurious-wakeups",
            "--stale-reads",
            "--timeout-chaos",
            "--interrupt-chaos",
            "exhaustive",
            "guided",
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
        ] {
            assert!(
                top_help.contains(needle),
                "top-level --help missing {needle}:\n{top_help}"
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
        ];
        assert_eq!(expected_subcommands.len(), 49);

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
            if name == "diagnose" {
                for needle in ["--log", "[infra]", "[code]"] {
                    assert!(
                        help.contains(needle),
                        "`rewind diagnose --help` missing `{needle}`:\n{help}"
                    );
                }
            }
            if name == "triage" {
                for needle in ["--run-id", "--log", "--suite", "--order-seeds"] {
                    assert!(
                        help.contains(needle),
                        "`rewind triage --help` missing `{needle}`:\n{help}"
                    );
                }
            }
            if name == "check" {
                for needle in [
                    "--strategy all",
                    "--all-deterministic",
                    "--strategy exhaustive --max-preemptions",
                    "--strategy guided",
                    "--shuffle-classpath",
                    "clustering",
                ] {
                    assert!(
                        help.contains(needle),
                        "`rewind check --help` missing `{needle}`:\n{help}"
                    );
                }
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
}
