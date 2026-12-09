---
name: rewind-gradle-build
description: >-
  Detect, diagnose, and fix flaky Gradle builds and concurrent JVM tests using
  Rewind (`rewind_gradle_diagnose`, `dev.rewind.diagnose`, Level 2
  `rewind_gradle_check_build` / `./gradlew rewindCheckBuild` / `rewindTaskOrder`,
  and Level 1 `./gradlew rewindCheck` / `rewind_check`). Use whenever a Gradle
  build or test suite fails, passes/fails depending on task order, produces
  nondeterministic artifacts, or has flaky JUnit 5 concurrency tests.
compatibility: "Requires Gradle wrapper (./gradlew), Java 17+, and rewind-mcp / rewindjvm."
---

# Rewind Gradle Build & Test Concurrency Verification

Rewind integrates with Gradle (`dev.rewind.jvm`, `dev.rewind.diagnose`, and `rewind-init.gradle.kts`)
at three levels:

- **Triage — Failure Capture & Triage (`dev.rewind.diagnose` / `rewind_gradle_diagnose`)**:
  `dev.rewind.diagnose` is a zero-overhead Gradle plugin that records failed tasks,
  failed tests, seeds, and versions into `build/reports/rewind/failure-report.json`
  whenever a build fails. Call `rewind_gradle_diagnose` **first** when any Gradle
  build or test suite fails: it parses `failure-report.json` (if present) and scans
  `**/build/test-results/**/TEST-*.xml` (so it also works on plain Gradle builds),
  deduplicates `failed_tests`, truncates stack traces (`max_stack_frames`), and
  emits `next_actions` pointing directly to `rewind_check` (failed tests) or
  `rewind_gradle_check_build` (non-test failed tasks).
- **Level 2 — Task-Order & Build Output Flakiness (`rewind_gradle_check_build` / `rewindCheckBuild` / `rewindTaskOrder`)**:
  Permutes independent sibling tasks deterministically using `SplitMix64(taskOrderSeed)`
  with cycle-free `mustRunAfter` constraints (preserving all declared `dependsOn`
  and project dependencies, running with `--rerun-tasks --no-build-cache`), logs the
  executed order to `build/reports/rewind/task-order.txt`, and reports
  `conflicting_task_pairs` and `output_variants` (`build/reports/rewind/build-flakiness.json`).
- **Level 1 — Concurrent JVM Test Verification (`./gradlew rewindCheck` / `rewind_check`)**:
  Compiles `testClasses`, resolves `testRuntimeClasspath`, runs `rewindjvm check --junit`,
  stores runs in `<projectDir>/.rewind/runs`, and writes `build/reports/rewind/index.html`.

## Workflow: Triage First (`rewind_gradle_diagnose`)

1. Call `rewind_gradle_diagnose(project_dir=...)` after any Gradle failure (before guessing tasks or test targets).
2. Follow the returned `next_actions`:
   - If `failed_tests` are reported, run the suggested `rewind_check(target="<Class#method>", runtime="jvm", seeds=50)` (Level 1) to find `decidingStep`.
   - If non-test `failed_tasks` are reported, run the suggested `rewind_gradle_check_build(project_dir=..., tasks=[...], seeds=10)` (Level 2) to check for task-order or missing-dependency flakiness.
   - If `status == "no_failures_found"`, the latest build artifacts show no failures.

## Workflow: Level 2 (Order-Dependent Gradle Builds & Output Drift)

1. **Search across 10–20 task-order seeds**:
   - Call `rewind_gradle_check_build(project_dir=..., tasks=[...], seeds=10, output_files=[...])`.
   - CLI equivalent: `./gradlew rewindCheckBuild -Prewind.buildTasks=:subproject-a:produceSharedArtifact,:subproject-b:consumeSharedArtifact -Prewind.seeds=10`.
2. **Inspect `conflicting_task_pairs` and `output_variants`**:
   - Each `(earlier_in_pass, later_in_pass)` pair identifies two tasks where `earlier_in_pass` consistently preceded `later_in_pass` in passing builds, while reversing or omitting `earlier_in_pass` caused failure or a distinct SHA-256 output variant.
3. **Fix the Gradle build graph in `build.gradle.kts`**:
   - Missing producer/consumer edge: declare `dependsOn(":subproject:producerTask")` or wire typed task outputs (`RegularFileProperty` / `DirectoryProperty`) into consumer inputs so Gradle infers the dependency cleanly.
   - Ordering-only constraint without hard execution dependency: add `mustRunAfter(...)`.
   - Shared mutable directories / nondeterministic outputs: isolate per-task output directories and normalize archive timestamps (`isPreserveFileTimestamps = false`, `isReproducibleFileOrder = true`).
4. **Verify across `seeds >= 10`**:
   - Re-run `rewind_gradle_check_build(..., seeds=10)` (or `./gradlew rewindCheckBuild ... -Prewind.seeds=10`) and confirm `failed == 0`, `output_variants <= 1`, and 100% pass rate.

## Workflow: Level 1 (Flaky JUnit 5 Tests in Gradle)

1. Run `./gradlew rewindCheck -Prewind.test=dev.rewind.examples.CounterTest#counterBuggy -Prewind.seeds=50` (note: `-Prewind.includeBuggy=true` is only needed when running `./gradlew test` against `@Tag("buggy")` tests).
   - For external Gradle repositories without `id("dev.rewind.jvm")`, pass `-I java/rewind-gradle-plugin/src/main/resources/rewind-init.gradle.kts`.
2. Pass the failing `runId` and `decidingStep` (store: `<projectDir>/.rewind/runs`) to `rewind_where` **before editing Java/Kotlin code**.
3. Fix the race, deadlock, or sleep barrier, then verify with `./gradlew rewindCheck -Prewind.seeds=200` (or `rewind_check` with `seeds >= 200`) and `./gradlew test`.

## Verified Gradle Property Reference

| Property / Flag | Effect |
| --- | --- |
| `-Prewind.buildTasks=<t1,t2,...>` | Comma-separated tasks tested by `rewindCheckBuild` |
| `-Prewind.taskOrderSeed=<S>` | Permutes independent tasks deterministically on any Gradle build |
| `-Prewind.test=<Class#method>` | Target filter for `rewindCheck` |
| `-Prewind.seeds=<N>` | Seed count for `rewindCheck` (`>= 200` post-fix) or `rewindCheckBuild` (`>= 10` post-fix) |
| `-Prewind.strategy=pct\|random` / `-Prewind.depth=<D>` | Scheduler strategy and PCT depth for `rewindCheck` |
| `-Prewind.runId=<ID>` / `-Prewind.from=<STEP>` / `-Prewind.seed=<S>` | Parameters for `rewindReplay` and `rewindFork` |
| `-Prewind.enabled=true` | Instruments standard `./gradlew test` (`forkEvery=1`, `maxParallelForks=1`, `-javaagent`) |
| `-I <path>/rewind-init.gradle.kts` | Injects `dev.rewind.jvm` into external Gradle builds |
