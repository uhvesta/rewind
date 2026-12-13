---
name: rewind-gradle-build
description: >-
  Detect, diagnose, and fix Gradle build failures, classpath ABI conflicts,
  task-order dependencies, undeclared task I/O, non-relocatable build caches,
  and nondeterministic build artifacts. Route captured `capsule-v1.json` repros
  to `rewind-repro`, JUnit test-internal thread concurrency to `rewind-debug`,
  and opt-in snapshot, port, executor, fault, or hermetic JDK boundaries to
  `rewind-boundary`.
compatibility: "Requires Gradle wrapper (./gradlew), Java 17+, and rewind / rewind-mcp."
---

# Rewind Gradle Build & Cache Verification

## Goal & Proof Bar

Turn Gradle build failures, ABI conflicts, missing task dependencies, cache misses, and nondeterministic artifacts into localized build-graph or task-I/O fixes.

- **Causal localization**: Identify `conflicting_task_pairs`, `output_variants`, or ABI/input drift via `diagnose`, `audit-bytecode --gradle`, `diff-artifacts --writers`, and `prove-build` (`PROVEN_BUILD_CAUSAL`) before editing build scripts.
- **Proof bar**: Pass **`seeds >= 10`** (`failed == 0`, `output_variants <= 1`) on `check-build` / `rewind_gradle_check_build`, pass `prove --verify` -> `FIXED` if a `proof.json` exists, and pass `verify-cache`, `verify-inputs --vm`, `verify-config-cache`, `verify-ic`, `audit-bytecode --gradle`, `audit-relocatability --vm-matrix`, and `audit-build-syscalls` audits.

## Mental Model & Decision Flow

Rewind layers passive build/classpath/history diagnosis over static Gradle bytecode auditing, Configuration Cache and incremental-compilation verification, BuildFS hermeticity auditing, `mustRunAfter` task-order perturbation (`check-build`), and adjacent-swap counterfactual proofs (`prove-build`). Route captured `capsule-v1.json` / `capsule-v2.bin` failures to `rewind-repro` and JUnit test-internal thread concurrency to `rewind-debug`.

1. **Diagnose build, bytecode & classpath drift**: Run `diagnose` / `rewind_gradle_diagnose`, then `why-failed`, `audit-classpath`, and `audit-bytecode --gradle` (static bytecode verification of Gradle tasks/`buildSrc`, plus `diff-build-inputs`, `suggest-task-annotations`, `bisect-change`, `check-history`) to surface ABI conflicts, undeclared properties, and recent build regressions.
2. **Perturb, bisect & prove task causality**: Run BuildFS / hermeticity `--targeted` `check-build` / `rewind_gradle_check_build` and `prove-build` (`PROVEN_BUILD_CAUSAL`) or `bisect-tasks` (with CoW `--parallel-clones` / `--snapshot-mode` acceleration), and inspect `diff-artifacts --writers` to attribute non-reproducible outputs to specific writer tasks.
3. **Audit caches, config-cache, incremental compilation, relocatability & syscalls, then verify**: Fix missing `dependsOn`/`mustRunAfter` edges, typed task I/O, and reproducible archives, then run `verify-cache`, `verify-inputs --vm`, `verify-config-cache` (2-run cold->warm Configuration Cache proof & problem parser), `verify-ic` (incremental vs clean `.class` ABI & bytecode fingerprint verification across Java/Kotlin/Scala), `audit-relocatability --vm-matrix`, and `audit-build-syscalls` (plus `verify-normalizers` / `fuzz-inputs`), re-verify any `proof.json` (`prove --verify` -> `FIXED`), and pass `check-build` / `rewind_gradle_check_build` across **`seeds >= 10`** (`failed == 0`, `output_variants <= 1`).

## SOT Pointers

- **CLI self-help**: `rewind --help` and `rewind <cmd> --help` for `diagnose`, `why-failed`, `audit-classpath`, `audit-bytecode`, `diff-build-inputs`, `suggest-task-annotations`, `bisect-change`, `check-history`, `check-build`, `prove-build`, `prove`, `bisect-tasks`, `diff-artifacts`, `verify-cache`, `verify-inputs`, `verify-config-cache`, `verify-ic`, `audit-relocatability`, `audit-build-syscalls`, `verify-normalizers`, and `fuzz-inputs`.
- **Gradle tasks**: `./gradlew help --task <task>` for `rewindCheckBuild`, `rewindTaskOrder`, `rewindDiffArtifacts`, `rewindExplainCache`, `rewindAuditBuild`, `rewindAuditCodegen`, `rewindStateMatrix`, `rewindCheckIncrementalCleanup`, and `rewindCheck`.
- **MCP tool schemas**: `rewind_gradle_diagnose`, `rewind_gradle_check_build`, `rewind_why_failed`, `rewind_audit_classpath`, `rewind_audit_bytecode`, `rewind_verify_cache`, `rewind_verify_inputs`, `rewind_verify_config_cache`, `rewind_verify_ic`, `rewind_prove`, and `rewind_repro`.
