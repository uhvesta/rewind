---
name: rewind-debug
description: >-
  Diagnose and fix in-process and single-suite JVM and Python test flakiness
  (data races, deadlocks, sleep/virtual-clock timing, test-order pollution,
  unseeded randomness, and statistical/environment classification). Route
  captured `capsule-v1.json` failures to `rewind-repro`, Gradle build/task/cache
  flakes to `rewind-gradle-build`, and async executor, port-isolation, RPC
  fault, snapshot, or hermetic JDK boundaries to `rewind-boundary`.
compatibility: "Requires rewind / rewind-mcp on PATH with rewindjvm, rewindpy, and rewind-agent-all.jar."
---

# Rewind Deterministic Concurrency Debugging

## Goal & Proof Bar

Turn intermittent in-process concurrency, timing, and ordering flakes into localized root causes and counterfactual fixes—never guesswork or sleep retries.

- **Localization & counterfactual proof**: Capture a failing `run_id`, inspect `where` / `rewind_where` at `decidingStep` before editing source code, and prove/re-verify fixes with `prove` (`rewind-proof/v1`) and `prove --verify <proof.json>` -> `FIXED`.
- **Outcome integrity**: Verify the 7-class `OutcomeBreakdown` (`target_pass`, `target_failure`, `instrumentation_abort`, `environment_failure`, `harness_error`, `target_not_reached`, `step_budget_exhausted`). 95% confidence bounds apply strictly over `valid_runs = target_pass + target_failure`—never count the other 5 outcomes as valid passes, and never suppress `unmanaged_error` or `divergence`. `step_budget_exhausted` means the run hit `--max-steps`: it is censored (not a pass, not a product failure, no CI is reported); raise `--max-steps` or inspect a possible livelock with `rewind where <runId>`.
- **Proof bar**: Re-run `check` / `rewind_check` for **`seeds >= 200`** (`failed == 0`, using adaptive seed scaling when pre-fix failure rates are low) plus the standard uninstrumented test suite.

## Mental Model & Decision Flow

Rewind executes managed threads under a single deterministic scheduler token (`check`), pairs schedule exploration with passive hazard/triage classification, and tracks exact causal pivots via canonical `events.jsonl` / `schedule.bin` artifacts. A persistent warm-worker pool accelerates sweeps and proofs with automatic sampled `eventHash` verification and fresh-process fallback (`--no-warm-pool` disables reuse when debugging process-global state); `--strategy exhaustive` applies DPOR pruning on provably independent disjoint memory steps while keeping conflicting or unknown steps; Python uses per-offset `sys.monitoring.DISABLE` (alongside lock-free JVM fast paths) to skip pure-local lines without hiding shared-state interleavings.

0. **Sweep unfamiliar repos or classify PR diffs**: Run `unleash` / `rewind_unleash` on a compiled JVM suite (`--cp`, `--test-classes`; it never compiles for you) to find flaky tests without a known failure: per-class baselines, then NonDex/order/clock-tz-locale/schedule probes chosen by a Thompson bandit; only failures that replay to the same `eventHash` with a passing twin are admitted (exit 1), each with a category, `repro` command and fix hint; exit 2 is inconclusive (nothing compiled, baselines failed), never an all-clear; on PRs, run `classify-diff` / `rewind_classify_diff` (DeFlaker-style diff classification) to separate `LikelyRegression` from `PreExistingFlake`.
1. **Triage & static audit first** (`triage`, `audit-bytecode`, `slice-crash`, plus `ls`, `cluster`, `scan`, `audit-blindspots`):
   - `statistical_hypothesis` -> pin RNG seeds or adjust alpha instead of running schedule sweeps.
   - `environment_failure` (`bind_collision`, timeouts, OOM) -> resolve environment collisions before blaming schedules.
   - `order_dependency` -> isolate with `bisect-order` / `replay-fork` (or `bisect-parallel` for parallel worker interference).
   - `harness_error` -> worker/agent failed before the test ran; fix the launch/harness, not test logic.
   - `outside_managed_boundary` -> run `why-no-repro` / `audit-blindspots` or route to `rewind-boundary`.
   - Static hazard / crash focus -> run `audit-bytecode` / `rewind_audit_bytecode` for static concurrency hazards, and `slice-crash` / `rewind_slice_crash` -> `check --strategy surgical --target-bci-set` to target crash-relevant bytecode sites.
2. **Reproduce & verify coverage** (`check` / `rewind_check`, `confirm`, `sleep-sweep`, `bisect-time`, `sweep-env`):
   - When default PCT misses deep/asymmetric interleavings, try `--strategy pct-sync`, `wakeup`, `conflict`, `starve`, `all` (deterministic portfolio), or `exhaustive --max-preemptions K` (bounded preemption BFS; `--seeds` is its run budget); `pos` and `trust` are not implemented and are rejected. Enable zero-FP detectors (`--sql-row-shuffle`, `--detect-fs-case-mismatch`, `--check-obstruction-freedom`) when targeting SQL row-order, case-sensitive filesystem, or lock-free progress assumptions.
   - `decidingStep == 0` indicates a deterministic single-threaded bug **only** when `steps > 0`, `replayable == true`, and `unmanaged_threads_observed` is 0/absent; otherwise threads ran outside Rewind's managed boundary.
   - If runs pass without reproducing or report `target_not_reached`, run `why-no-repro` / `rewind_why_no_repro` (7 control-plane checks) before concluding the bug is fixed.
3. **Localize before editing**: Always call `where` / `rewind_where` at `decidingStep` before editing source code. Never dump raw `events.jsonl`; keep `events` / `rewind_events` queries bounded (`<= 30` steps). Use `replay`, `fork` / `fork-sweep` / `replay-fork`, `minimize`, `diff-runs`, and `prove` to isolate the minimal switch.
4. **Fix & prove**: Fix the underlying synchronization, ordering, or clock/RNG bug, re-verify any saved proof with `prove --verify <proof.json>` -> `FIXED`, and satisfy **`seeds >= 200`** (`failed == 0` over `valid_runs`) plus the uninstrumented suite.

## SOT Pointers

- **CLI self-help**: `rewind --help` and `rewind <subcommand> --help` for `unleash`, `classify-diff`, `triage`, `audit-bytecode`, `slice-crash`, `check`, `where`, `why-no-repro`, `events`, `replay`, `fork`, `fork-sweep`, `prove`, `confirm`, `minimize`, `diff-runs`, `cluster`, `scan`, `audit-blindspots`, `sleep-sweep`, `bisect-time`, `sweep-env`, `bisect-order`, `bisect-parallel`, `replay-fork`, `ls`, `jvm`, and `py`.
- **MCP tool schemas**: `rewind_unleash`, `rewind_classify_diff`, `rewind_audit_bytecode`, `rewind_slice_crash`, `rewind_check`, `rewind_why_no_repro`, `rewind_where`, `rewind_events`, `rewind_replay`, `rewind_fork`, `rewind_prove`, and `rewind_ls`.
