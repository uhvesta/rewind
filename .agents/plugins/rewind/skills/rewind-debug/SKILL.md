---
name: rewind-debug
description: >-
  Diagnose and fix flaky multi-threaded tests, race conditions, deadlocks,
  virtual-clock timing bugs, test-order pollution, and unseeded randomness in
  Java/JVM and Python projects using Rewind. Use whenever a test fails
  intermittently, deadlocks, depends on sleep timing, or exhibits
  non-deterministic ordering.
compatibility: "Requires rewind / rewind-mcp on PATH with rewindjvm, rewindpy, and rewind-agent-all.jar."
---

# Rewind Deterministic Concurrency Debugging

## Intent & Outcome

Turn intermittent concurrency, timing, and ordering bugs into deterministic, localized root causes and verified fixes—never guesswork or sleep retries. A successful outcome requires:

1. **Reproduced failure** with a recorded `run_id` (or `decidingStep == 0` with `steps > 0`, `replayable == true`, and `unmanaged_threads_observed` 0/absent confirming a deterministic single-threaded bug).
2. **Localized root cause** inspected via `where` / `rewind_where` at `decidingStep` (or `failure.step` / `divergence.step`) *before* editing source code.
3. **Verified fix** meeting the proof bar with zero suppressed determinism errors (`unmanaged_error` or `divergence`).

## How Rewind Works (Brief Overview)

Rewind separates diagnosis into two layers. **Layer 0 (passive observation)** surfaces latent hazards without perturbing execution order—including Goodlock lock-order cycles (`--detect-lock-cycles`), lockset data races (`--detect-races`), port leaks (`--detect-port-leaks`), static mutation (`--check-static-mutation`), check-then-act patterns (`--detect-check-then-act`), static/classpath audits (`scan`, `audit-blindspots`, `audit-classpath`), and post-failure triage (`triage`, `diagnose`).

**Layer 1 (seeded perturbation & cooperative scheduling)** executes threads under a single deterministic scheduler token across interleaving strategies (`pct`, `pct-sync`, `wakeup`, `conflict`, `random`, `exhaustive` bounded-preemption BFS, `guided` causal-edge feedback, `all` portfolio) plus `--all-deterministic` virtual clocks/PRNG/entropy, `--shuffle-classpath`, `--collection-shuffle`, and `--detect-fragile-asserts`. Every run records canonical `events.jsonl` and `schedule.bin` artifacts hashed with SHA-256 (`eventHash`), enabling exact replay (`replay`, `replay-fork`), `decidingStep` localization, delta-debugging/bisection, and `next:` pointers.

## Workflow & Proof Bar

1. **Triage & Scan**: Run `rewind triage` first (or `rewind repro --last` / `rewind_repro` when a Gradle build captured `build/reports/rewind/capsule-v1.json`) to classify order dependencies, `environment_failure` (including `bind_collision`, wall timeouts, or OOM/infra crashes), `statistical_hypothesis` (statistical/tolerance failures with entropy reads—pin RNG seeds or adjust alpha rather than running schedule seed sweeps), `harness_error` (agent/worker failed before the test ran, not a test bug), or zero-step boundary escapes before spending 200 schedule seeds; inspect existing runs (`ls`), cluster failures (`cluster`), or run passive checks (`diagnose`, `scan`, `audit-blindspots`, `audit-classpath`).
2. **Reproduce & Isolate**: Search schedules (`check` / `rewind_check`), confirm or sweep timing/env/order/history (`confirm`, `sleep-sweep`, `bisect-time`, `sweep-env`, `bisect-order`, `bisect-parallel`, `bisect-change`). `decidingStep == 0` indicates a deterministic single-threaded bug **only** when `steps > 0`, `replayable == true`, and `unmanaged_threads_observed` is 0/absent—if so, stop schedule exploration and debug as single-threaded logic. If `steps == 0`, `replayable == false`, or unmanaged threads were observed, threads ran outside Rewind's managed boundary: do **not** conclude it is single-threaded (check `unmanaged_threads_observed`, `-javaagent` / `--preempt-on line`, `rewind triage`, or `rewind audit-blindspots`). When `rewind check` passes without reproducing (or reports `target_not_reached`), inspect its all-pass control footer and run `rewind why-no-repro` / `rewind_why_no_repro` (optionally with `--capsule` comparison) to verify target execution (`target_reached`), managed/adopted/unmanaged threads, controlled vs. uncontrolled callbacks, external boundaries, virtual clock usage, and schedule diversity.
3. **Localize**: Inspect `where` / `rewind_where` at `decidingStep` *before* editing code (never dump raw `events.jsonl`); use bounded `events` / `rewind_events` queries (`<= 30` steps) only if wider context is needed.
4. **Minimize, Diff & Counterfactual Proof**: Use `replay` (`identical=true`), `fork` / `fork-sweep` / `replay-fork`, `minimize` (`ddmin`), `diff-runs`, or `rewind prove <run_id>` to verify single-step counterfactual Necessity & Sufficiency via `branch_points.json` (and re-verify saved proofs with `rewind prove --verify <proof.json>`).
5. **Fix & Prove**: Fix the root cause (canonical locks, explicit completion signals, deterministic seeding/assertions)—never suppress `unmanaged_error` or `divergence`, and treat `harness_error` as an agent/worker failure before the test ran rather than a test bug. Re-run `check` / `rewind_check` with **`seeds >= 200`** (`failed == 0`)—guided by 95% confidence bounds and adaptive seed scaling when pre-fix failure rates are low—plus the standard uninstrumented test suite (`./gradlew test`, `uv run pytest`, or `bazel test`). Verify the 6-class `OutcomeBreakdown` (`target_pass`, `target_failure`, `instrumentation_abort`, `environment_failure`, `harness_error`, `target_not_reached`): confidence bounds are computed strictly over `valid_runs = target_pass + target_failure`, never counting `target_not_reached`, `instrumentation_abort`, `environment_failure`, or `harness_error` as valid passing schedules.

## Where to Learn Exact Tool Usage

Discover flags, algorithms, and concrete examples directly from the tools rather than memorizing flag tables:

- **CLI self-help**: `rewind --help` and `rewind <subcommand> --help` for `repro`, `triage`, `diagnose`, `scan`, `audit-blindspots`, `audit-classpath`, `check`, `why-no-repro`, `confirm`, `cluster`, `sleep-sweep`, `bisect-time`, `sweep-env`, `where`, `events`, `replay`, `replay-fork`, `fork`, `fork-sweep`, `diff-runs`, `minimize`, `prove`, `bisect-order`, `bisect-parallel`, `bisect-change`, and `ls`.
- **MCP tool schemas**: Inspect the `rewind` MCP server schemas (`rewind_repro`, `rewind_ls`, `rewind_check`, `rewind_why_no_repro`, `rewind_where`, `rewind_events`, `rewind_replay`, `rewind_fork`, `rewind_prove`, `rewind_gradle_diagnose`, `rewind_gradle_check_build`).
