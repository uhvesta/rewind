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

Rewind separates diagnosis into two layers. **Layer 0 (passive observation)** surfaces latent hazards without perturbing execution order—such as Goodlock lock-order cycle detection (`--detect-lock-cycles`), lockset data-race detection (`--detect-races`), resource/subprocess leak checks, and post-failure triage (`diagnose`). **Layer 1 (seeded perturbation & cooperative scheduling)** executes threads under a single deterministic scheduler token controlling interleavings (`pct`, `pct-sync`, `wakeup`, `conflict`, `random` with PCT auto-calibration), synchronization primitives, virtual clocks, and PRNG/entropy seeds. Every run writes canonical `events.jsonl` and `schedule.bin` artifacts hashed with SHA-256 (`eventHash`), enabling exact replay, binary-search localization of `decidingStep`, delta-debugging (`minimize`, `bisect-order`, `bisect-parallel`), and side-by-side run diffing (`diff-runs`). Every command and MCP response emits `next:` pointers guiding the next step.

## Workflow & Proof Bar

1. **Reproduce**: Inspect existing failures (`ls`) or search schedules (`check` / `rewind_check`; or `bisect-order` / `bisect-parallel` when isolating multi-test pollution or parallel collisions). If `decidingStep == 0`, stop schedule exploration immediately and debug as single-threaded logic.
2. **Localize**: Inspect `where` / `rewind_where` at `decidingStep` before editing code (rather than reading raw `events.jsonl`); use bounded `events` / `rewind_events` queries (`<= 30` steps) only when wider context is needed.
3. **Minimize / Diff / Verify Causality**: Use `replay` (confirm `identical=true`), `fork` / `fork-sweep` (confirm passing counterfactuals), `minimize` (shrink failing context switches via `ddmin`), or `diff-runs` (pinpoint first divergence between passing and failing runs).
4. **Fix**: Address the root cause—mutual exclusion for races, canonical lock ordering for deadlocks, explicit completion signals instead of `sleep`, seeded PRNG or order-independent assertions. Never suppress `unmanaged_error` (escaped OS threads / blocking syscalls) or `divergence` (leaked wall clock / external state).
5. **Prove**: Re-run `check` / `rewind_check` with **`seeds >= 200`** (`failed == 0`), plus the standard uninstrumented test suite (`./gradlew test`, `uv run pytest`, or `bazel test`).

## Where to Learn Exact Tool Usage

Discover flags, algorithms, and concrete examples directly from the tools rather than memorizing flag tables:

- **CLI self-help**: `rewind --help` and `rewind <subcommand> --help` for `diagnose`, `check`, `where`, `events`, `replay`, `fork`, `fork-sweep`, `diff-runs`, `minimize`, `bisect-order`, `bisect-parallel`, `check-build`, `diff-artifacts`, and `ls`.
- **MCP tool schemas**: Inspect the `rewind` MCP server schemas (`rewind_ls`, `rewind_check`, `rewind_where`, `rewind_events`, `rewind_replay`, `rewind_fork`, `rewind_gradle_diagnose`, `rewind_gradle_check_build`).
