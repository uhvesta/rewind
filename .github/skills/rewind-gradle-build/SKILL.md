---
name: rewind-gradle-build
description: >-
  Detect, diagnose, and fix flaky Gradle builds (task-order dependencies, cache
  misses, nondeterministic artifacts) and flaky concurrent JVM tests in Gradle
  projects using Rewind. Use whenever a Gradle build or test suite fails,
  depends on task order, produces nondeterministic outputs, or has intermittent
  JUnit concurrency failures.
compatibility: "Requires Gradle wrapper (./gradlew), Java 17+, and rewind / rewind-mcp."
---

# Rewind Gradle Build & Test Concurrency Verification

## Intent & Outcome

Turn order-dependent Gradle build failures, artifact nondeterminism, cache misses, and flaky JVM concurrency tests into localized, reproducible root causes and verified fixes. A successful outcome requires:

1. **Reproduced failure or drift** with recorded evidence (`conflicting_task_pairs` / `output_variants` for build flakiness, or a failing `run_id` for concurrent tests).
2. **Localized root cause** inspected via `diagnose`, `diff-artifacts`, or `where` / `rewind_where` at `decidingStep` *before* editing build scripts or Java/Kotlin code.
3. **Verified fix** meeting the proof bar with zero suppressed determinism errors (`unmanaged_error` or `divergence`).

## How Rewind Works (Brief Overview)

Rewind combines passive build/runtime observation with seeded perturbation across Gradle builds and JVM tests. **Layer 0 (passive observation)** records failed tasks and tests without perturbing execution (`dev.rewind.diagnose` / `diagnose`), diffs task input fingerprints to explain incremental/cache misses (`explainCache`), and flags latent runtime hazards (`--detect-lock-cycles`, `--detect-races`). **Level 2 (build-graph perturbation)** shuffles independent sibling tasks deterministically using `SplitMix64` `mustRunAfter` edges (`check-build` / `rewindCheckBuild` / `rewindTaskOrder`) and hashes declared outputs to surface `conflicting_task_pairs` and `output_variants`, while `diff-artifacts` diffs ZIP/JAR/directory entries. **Level 1 (JVM concurrency scheduling)** runs tests under a single cooperative virtual-time token (`rewindCheck` / `check`), recording `events.jsonl`, `schedule.bin`, and `next:` pointers to localize `decidingStep`.

## Workflow & Proof Bar

1. **Triage first**: Run `diagnose` / `rewind_gradle_diagnose` after any Gradle failure to separate test failures from non-test task failures and follow its `next:` pointers.
2. **Build flakiness (Level 2)**: Reproduce across task-order seeds (`check-build` / `rewind_gradle_check_build` / `rewindCheckBuild`), inspect `conflicting_task_pairs` and compare differing outputs with `diff-artifacts` (or `explainCache` for cache misses), fix missing `dependsOn`/`mustRunAfter`/typed task I/O wiring or non-reproducible archive timestamps in `build.gradle.kts`, then prove with **`seeds >= 10`** (`failed == 0`, `output_variants <= 1`).
3. **Test concurrency (Level 1)**: Reproduce with `check` / `rewind_check` / `rewindCheck`, localize at `decidingStep` via `where` / `rewind_where` before editing code, use `minimize` / `diff-runs` / `fork` as needed, fix the race/deadlock/sleep barrier (never suppressing `unmanaged_error` or `divergence`), and prove with **`seeds >= 200`** (`failed == 0`) plus `./gradlew test`.

## Where to Learn Exact Tool Usage

Discover flags, Gradle properties, and concrete examples directly from the tools rather than memorizing flag tables:

- **CLI self-help**: `rewind --help` and `rewind <subcommand> --help` for `diagnose`, `check`, `where`, `events`, `replay`, `fork`, `fork-sweep`, `diff-runs`, `minimize`, `bisect-order`, `bisect-parallel`, `check-build`, `diff-artifacts`, `ls`, and `install-gradle`.
- **Gradle & MCP schemas**: Inspect `./gradlew help --task <task>` (`rewindCheck`, `rewindCheckBuild`, `rewindTaskOrder`, `rewindDiffArtifacts`, `rewindExplainCache`, `rewindAuditBuild`, `rewindReplay`, `rewindFork`) and the `rewind` MCP tool schemas (`rewind_gradle_diagnose`, `rewind_gradle_check_build`, `rewind_check`, `rewind_where`, `rewind_events`, `rewind_replay`, `rewind_fork`, `rewind_ls`).
