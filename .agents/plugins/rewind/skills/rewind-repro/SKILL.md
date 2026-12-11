---
name: rewind-repro
description: >-
  Manage failure-only always-on Gradle profiling (`install-gradle --always-on`),
  reproduce failed Gradle builds or tests from `rewind-capsule/v1` capsules,
  separate `[PROVEN]` from `[candidate]` culprit source ranges, and diagnose
  all-pass runs (`why-no-repro`). Route direct single-suite test debugging
  without a capsule to `rewind-debug`, Gradle build/task/cache diagnosis to
  `rewind-gradle-build`, and opt-in boundary controls to `rewind-boundary`.
compatibility: "Requires rewind / rewind-mcp on PATH; Gradle capsules require ./gradlew and Java 17+."
---

# Rewind Failure Capsule Reproduction & No-Repro Diagnosis

## Goal & Proof Bar

Reproduce failed CI or local Gradle builds and tests directly from captured `rewind-capsule/v1` snapshots—or explain why local reruns stay green—without manually reconstructing classpaths, JVM flags, or schedule seeds.

- **Clear verdict & mismatch visibility**: `repro` / `rewind_repro` runs a 6-stage pipeline reporting cross-machine `envMismatches` (OS, JDK, CPU, classpath) and a structured verdict: `deterministic_failure`, `flake_proven` (`schedule` | `order` | `environment` | `time`), `flake_suspected`, `infrastructure`, or `inconclusive`.
- **Ranked culprit ranges**: Separate `[PROVEN]` (`rewind-proof/v1`) from `[candidate]` `culpritRanges`, and inspect `where` / `rewind_where` before editing source code.
- **No-repro explanation & proof bar**: When reruns stay green, `why-no-repro` / `rewind_why_no_repro` audits all 7 control-plane checks. After fixing the culprit, pass **`seeds >= 200`** (`failed == 0` over `valid_runs`), `prove --verify` -> `FIXED`, plus the uninstrumented suite.

## Mental Model & Decision Flow

**Always-on failure-only profiling** (`install-gradle --always-on`) keeps green Gradle builds at zero disk writes via in-memory ring buffers and persists `build/reports/rewind/capsule-v1.json` only on failure across Tier 0 (metadata/launch), Tier 1 (lightweight events), and Tier 2 (`rewind-sync-sketch/v1`). Disable per build with `-Prewind.profile=off` / `REWIND_PROFILE=off` or remove cleanly with `--uninstall`. **Capsule reproduction** (`repro`) replays that snapshot through environment validation, infrastructure classification, baseline/order probing, sketch-guided schedule search, and counterfactual proof (`prove`).

1. **Ensure capture (optional)**: Enable failure-only capture once with `rewind install-gradle --always-on` (use `-Prewind.profile=off` or `REWIND_PROFILE=off` to skip a single build, or `--uninstall` to remove).
2. **Reproduce from capsule**: Run `repro --last`, `repro <capsule-path>`, or `rewind_repro`, and check `envMismatches` first when crossing machines or CI runners.
3. **Follow the verdict**:
   - `flake_proven` / `deterministic_failure`: Inspect `[PROVEN]` vs `[candidate]` `culpritRanges` via `where` / `rewind_where` before editing; apply the fix, confirm `prove --verify` -> `FIXED`, and pass **`seeds >= 200`** (`failed == 0` over `valid_runs`) plus the uninstrumented suite.
   - `infrastructure`: Resolve the flagged environment/tooling issue (`triage`) before blaming test logic (or use `rewind-boundary` for `--port-isolation` or hermetic JDKs).
   - All-pass / `flake_suspected` / `inconclusive`: Run `why-no-repro` / `rewind_why_no_repro` (with optional `--capsule` comparison) across the 7 control-plane checks and close any unmanaged boundary or environment mismatch.

## SOT Pointers

- **CLI self-help**: `rewind <cmd> --help` for `repro`, `why-no-repro`, `install-gradle`, `triage`, `where`, `prove`, and `check`.
- **MCP tool schemas**: `rewind_repro`, `rewind_why_no_repro`, `rewind_where`, `rewind_prove`, and `rewind_check`.
