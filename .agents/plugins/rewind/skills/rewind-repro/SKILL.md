---
name: rewind-repro
description: >-
  Reproduce failed Gradle builds or tests from failure-only profile capsules
  (`rewind-capsule/v1`), separate proven from candidate culprit source ranges,
  diagnose all-pass runs (`why-no-repro`), and manage the always-on Gradle
  profile (`install-gradle --always-on`).
compatibility: "Requires rewind / rewind-mcp on PATH; Gradle capsules require ./gradlew and Java 17+."
---

# Rewind Failure Capsule Reproduction & No-Repro Diagnosis

## Intent & Outcome

Turn a CI or local Gradle failure into a deterministic reproduction with localized culprit code ranges—or explain why all local runs pass—without manually reconstructing classpaths, JVM args, or schedule seeds. A successful outcome requires:

1. **Clear verdict**: `repro` classifies the capsule as `deterministic_failure`, `flake_proven` (`schedule`, `order`, `environment`, `time`), `flake_suspected`, `infrastructure`, or `inconclusive`—with explicit local vs. capsule OS/JDK/CPU/classpath mismatch reporting.
2. **Ranked culprit localization**: `[PROVEN]` vs. `[candidate]` source ranges (`culpritRanges`) backed by counterfactual proof (`rewind-proof/v1`) before editing source code.
3. **Explained non-reproduction**: When all runs pass, `why-no-repro` pinpoints which of the 7 control-plane checks (`target_executed`, `threads`, `callbacks`, `external_boundaries`, `clock`, `environment`, `schedule_diversity`) blocked reproduction.

## How Rewind Works (Brief Overview)

**Always-on failure-only capture** (`rewind install-gradle --always-on`) installs an init script that incurs zero disk writes on green Gradle builds and writes `build/reports/rewind/capsule-v1.json` (`rewind-capsule/v1`) only when a task or test fails, capturing launch metadata, log signatures, and synchronization sketches (`rewind-sync-sketch/v1`).

**6-stage capsule reproduction** (`repro` / `rewind_repro`) validates local OS/JDK/CPU/classpath compatibility, classifies known infrastructure signatures, runs uninstrumented baselines, probes test-order dependencies (`triage`), searches `SyncSketchV1`-guided schedules, and drives counterfactual proof (`prove`) to separate `[PROVEN]` from `[candidate]` culprit ranges. When local reruns stay green, `why-no-repro` / `rewind_why_no_repro` audits target execution, unmanaged threads/callbacks, I/O/clock escapes, and schedule diversity (optionally against `--capsule`).

## Workflow & Proof Bar

1. **Enable or remove always-on capture**: Install the lightweight failure-only Gradle profile once with `rewind install-gradle --always-on` (disable per build via `-Prewind.profile=off` / `REWIND_PROFILE=off`, or remove cleanly via `rewind install-gradle --uninstall`).
2. **Reproduce from capsule**: After any failure, run `rewind repro --last` (or `rewind repro <capsule-path>`, or `rewind_repro`) rather than manual seed sweeps. Inspect `envMismatches` first when reproducing a CI or cross-machine capsule.
3. **Follow the verdict & proof bar**:
   - `flake_proven` / `deterministic_failure`: Inspect `failingRunId` via `where` / `rewind_where` at the proven pivot step before editing; fix the root cause and prove with **`seeds >= 200`** on `check` / `rewind_check` (`failed == 0` over `valid_runs`) plus the uninstrumented suite.
   - `infrastructure` / `triage`: Resolve the flagged environment, bind, or OOM/tooling failure before blaming test logic.
   - All-pass / `flake_suspected` / `inconclusive`: Run `rewind why-no-repro` / `rewind_why_no_repro` (passing `--capsule` when comparing against CI) and close any unmanaged boundary or environment gap exposed.

## Where to Learn Exact Tool Usage

Discover flags, profile tiers, and output schemas directly from the tools rather than memorizing flag tables:

- **CLI self-help**: `rewind repro --help`, `rewind why-no-repro --help`, `rewind install-gradle --help`, and `rewind triage --help`.
- **MCP tool schemas**: Inspect `rewind_repro` and `rewind_why_no_repro` (plus `rewind_where`, `rewind_check`, and `rewind_prove`) on the `rewind` MCP server.
