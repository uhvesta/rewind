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

1. **Reproduced failure** with a recorded `run_id` (or `decidingStep == 0` confirming a deterministic single-threaded bug).
2. **Localized root cause** inspected via `where` / `rewind_where` at `decidingStep` (or `failure.step` / `divergence.step`) *before* editing source code.
3. **Verified fix** meeting the proof bar with zero suppressed determinism errors (`unmanaged_error` or `divergence`).

## How Rewind Works (Brief Overview)

Rewind separates diagnosis into two layers. **Layer 0 (passive observation)** surfaces latent hazards without perturbing execution order—including Goodlock lock-order cycles (`--detect-lock-cycles`), lockset data races (`--detect-races`), port leaks (`--detect-port-leaks`), static mutation (`--check-static-mutation`), check-then-act patterns (`--detect-check-then-act`), static/classpath audits (`scan`, `audit-blindspots`, `audit-classpath`), and post-failure triage (`diagnose`).

**Layer 1 (seeded perturbation & cooperative scheduling)** executes threads under a single deterministic scheduler token across interleaving strategies (`pct`, `pct-sync`, `wakeup`, `conflict`, `random`, `exhaustive` bounded-preemption BFS, `guided` causal-edge feedback, `all` portfolio) plus `--all-deterministic` virtual clocks/PRNG/entropy, `--shuffle-classpath`, `--collection-shuffle`, and `--detect-fragile-asserts`. Every run records canonical `events.jsonl` and `schedule.bin` artifacts hashed with SHA-256 (`eventHash`), enabling exact replay (`replay`, `replay-fork`), `decidingStep` localization, delta-debugging/bisection, and `next:` pointers.

## Workflow & Proof Bar

1. **Triage & Scan**: Inspect existing runs (`ls`), cluster failures (`cluster`), or run passive checks (`diagnose`, `scan`, `audit-blindspots`, `audit-classpath`).
2. **Reproduce & Isolate**: Search schedules (`check` / `rewind_check`), confirm or sweep timing/env/order/history (`confirm`, `sleep-sweep`, `bisect-time`, `sweep-env`, `bisect-order`, `bisect-parallel`, `bisect-change`). If `decidingStep == 0`, stop schedule exploration immediately and debug as single-threaded logic.
3. **Localize**: Inspect `where` / `rewind_where` at `decidingStep` *before* editing code (never dump raw `events.jsonl`); use bounded `events` / `rewind_events` queries (`<= 30` steps) only if wider context is needed.
4. **Minimize, Diff & Counterfactual Proof**: Use `replay` (`identical=true`), `fork` / `fork-sweep` / `replay-fork`, `minimize` (`ddmin`), `diff-runs`, or `rewind prove <run_id>` to verify single-step counterfactual Necessity & Sufficiency via `branch_points.json` (and re-verify saved proofs with `rewind prove --verify <proof.json>`).
5. **Fix & Prove**: Fix the root cause (canonical locks, explicit completion signals, deterministic seeding/assertions)—never suppress `unmanaged_error` or `divergence`. Re-run `check` / `rewind_check` with **`seeds >= 200`** (`failed == 0`), plus the standard uninstrumented test suite (`./gradlew test`, `uv run pytest`, or `bazel test`).

## Where to Learn Exact Tool Usage

Discover flags, algorithms, and concrete examples directly from the tools rather than memorizing flag tables:

- **CLI self-help**: `rewind --help` and `rewind <subcommand> --help` for `diagnose`, `scan`, `audit-blindspots`, `audit-classpath`, `check`, `confirm`, `cluster`, `sleep-sweep`, `bisect-time`, `sweep-env`, `where`, `events`, `replay`, `replay-fork`, `fork`, `fork-sweep`, `diff-runs`, `minimize`, `prove`, `bisect-order`, `bisect-parallel`, `bisect-change`, and `ls`.
- **MCP tool schemas**: Inspect the `rewind` MCP server schemas (`rewind_ls`, `rewind_check`, `rewind_where`, `rewind_events`, `rewind_replay`, `rewind_fork`, `rewind_gradle_diagnose`, `rewind_gradle_check_build`).
