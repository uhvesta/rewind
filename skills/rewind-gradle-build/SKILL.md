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

Rewind combines passive observation with seeded perturbation across Gradle builds and JVM tests. **Layer 0 (passive observation)** records failed tasks/tests (`dev.rewind.diagnose`, `diagnose`, `why-failed`), audits classpaths, build scripts, codegen, relocatability, and git history (`audit-classpath`, `rewindAuditBuild`, `rewindAuditCodegen`, `audit-relocatability`, `check-history`), explains input/cache drift (`rewindExplainCache`, `diff-build-inputs`, `suggest-task-annotations`), and flags runtime hazards (`--detect-lock-cycles`, `--detect-races`).

**Level 2 (build-graph & input perturbation)** shuffles independent sibling tasks via `SplitMix64` `mustRunAfter` edges (`check-build` / `rewindCheckBuild` / `rewindTaskOrder`), probes state/cleanup/overlap/offline traps (`rewindStateMatrix`, `rewindCheckIncrementalCleanup`, `-Prewind.overlapGateSeed`, `-Prewind.offlineTrap`), checks cache/normalizer/input fidelity (`verify-cache`, `verify-inputs`, `verify-normalizers`, `fuzz-inputs`), and diffs outputs (`diff-artifacts` / `rewindDiffArtifacts`) to surface `conflicting_task_pairs` and `output_variants`. **Level 1 (JVM concurrency scheduling)** runs tests under a single cooperative virtual-time token (`rewindCheck` / `check`), recording `events.jsonl`, `schedule.bin`, and `next:` pointers.

## Workflow & Proof Bar

1. **Triage first**: Run `diagnose`, `why-failed`, or `rewind_gradle_diagnose` after any Gradle failure—or `rewind repro --last` / `rewind_repro` when a failure capsule (`build/reports/rewind/capsule-v1.json`, enabled zero-edit across builds via `rewind install-gradle --always-on`) is present—plus `audit-classpath`, `rewindAuditBuild`, `rewindAuditCodegen`, or `check-history` when suspecting build/classpath drift, and follow `next:` pointers.
2. **Build flakiness (Level 2)**: Reproduce across seeds (`check-build` / `rewind_gradle_check_build` / `rewindCheckBuild` / `rewindStateMatrix`), isolate culprits (`bisect-tasks`, `bisect-change`), prove adjacent-swap task-order counterfactual Necessity & Sufficiency via `rewind prove-build -- <tasks...>` (`-Prewind.swapTaskPair` / `-Prewind.forceTaskOrder`), inspect `conflicting_task_pairs` and cache/input drift (`diff-artifacts`, `rewindExplainCache`, `verify-cache`, `verify-inputs`, `verify-normalizers`, `fuzz-inputs`, `audit-relocatability`, `diff-build-inputs`, `suggest-task-annotations`, `rewindCheckIncrementalCleanup`), fix missing `dependsOn`/`mustRunAfter`/typed I/O/reproducible-archive wiring, then prove with **`seeds >= 10`** (`failed == 0`, `output_variants <= 1`).
3. **Test concurrency (Level 1)**: Reproduce with `check` / `rewind_check` / `rewindCheck`, localize at `decidingStep` via `where` / `rewind_where` before editing code, use `minimize` / `diff-runs` / `fork` / `rewind prove <run_id>` (and `rewind prove --verify <proof.json>`) as needed, fix the root cause (never suppressing `unmanaged_error` or `divergence`), and prove with **`seeds >= 200`** (`failed == 0`) plus `./gradlew test`.

## Where to Learn Exact Tool Usage

Discover flags, Gradle properties, and concrete examples directly from the tools rather than memorizing flag tables:

- **CLI self-help**: `rewind --help` and `rewind <subcommand> --help` for `diagnose`, `repro`, `why-failed`, `audit-classpath`, `check-build`, `prove-build`, `bisect-tasks`, `verify-cache`, `verify-inputs`, `verify-normalizers`, `fuzz-inputs`, `audit-relocatability`, `diff-build-inputs`, `suggest-task-annotations`, `check-history`, `bisect-change`, `diff-artifacts`, `check`, `where`, `events`, `replay`, `fork`, `fork-sweep`, `prove`, `ls`, and `install-gradle` (`--always-on`).
- **Gradle & MCP schemas**: Inspect `./gradlew help --task <task>` (`rewindCheck`, `rewindCheckBuild`, `rewindTaskOrder`, `rewindStateMatrix`, `rewindCheckIncrementalCleanup`, `rewindAuditCodegen`, `rewindAuditBuild`, `rewindExplainCache`, `rewindDiffArtifacts`, `rewindReplay`, `rewindFork`) and the `rewind` MCP tool schemas (`rewind_repro`, `rewind_gradle_diagnose`, `rewind_gradle_check_build`, `rewind_check`, `rewind_where`, `rewind_events`, `rewind_replay`, `rewind_fork`, `rewind_prove`, `rewind_why_no_repro`, `rewind_ls`).
