---
name: rewind-repro
description: >-
  Manage failure-only always-on profiling across Gradle, Maven, and pytest
  (`install-gradle --always-on`, `install-maven --always-on`,
  `install-pytest --always-on`), import CI logs or JUnit XML via
  `import-failure`, reproduce failures from `capsule-v2.bin` (7-stage
  Flake-vs-Consistent) and `capsule-v1.json`, separate `[PROVEN]` from
  `[candidate]` culprit source ranges, and diagnose all-pass runs
  (`why-no-repro`). Route direct single-suite test debugging without a capsule
  to `rewind-debug`, Gradle build/task/cache diagnosis to `rewind-gradle-build`,
  and opt-in boundary controls to `rewind-boundary`.
compatibility: "Requires rewind / rewind-mcp on PATH; Gradle/Maven capsules require Java 17+."
---

# Rewind Failure Capsule Reproduction & No-Repro Diagnosis

## Goal & Proof Bar

Reproduce failed CI or local Gradle, Maven, and pytest builds/tests directly from captured `capsule-v2.bin` (`rewind-capsule/v2`) or `capsule-v1.json` (`rewind-capsule/v1`) snapshots, or synthesize capsules offline from CI logs/JUnit XML (`import-failure`), without manually reconstructing classpaths, JVM flags, or schedule seeds.

- **Clear verdict & mismatch visibility**: `repro` / `rewind_repro` runs the `capsule-v2` 7-stage Flake-vs-Consistent pipeline (compatible with `capsule-v1.json`), reporting cross-machine `envMismatches` (OS, JDK, CPU, classpath) and a structured verdict: `deterministic_failure`, `flake_proven` (`schedule` | `order` | `environment` | `time`), `flake_suspected`, `infrastructure`, or `inconclusive`.
- **Ranked culprit ranges**: Separate `[PROVEN]` (`rewind-proof/v1`) from `[candidate]` `culpritRanges`, and inspect `where` / `rewind_where` before editing source code.
- **No-repro explanation & proof bar**: When reruns stay green, `why-no-repro` / `rewind_why_no_repro` audits all 7 control-plane checks. After fixing the culprit, pass **`seeds >= 200`** (`failed == 0` over `valid_runs`), `prove --verify` -> `FIXED`, plus the uninstrumented suite.

## Mental Model & Decision Flow

**Always-on failure-only profiling** across all 3 ecosystems (`install-gradle --always-on`, `install-maven --always-on`, `install-pytest --always-on`; check state with `--status` or remove with `--uninstall`) keeps green runs at zero disk writes via in-memory ring buffers and persists failure capsules only on failure (`-Prewind.profile=off` / `REWIND_PROFILE=off` disables per Gradle build). **Zero-install CI import** (`import-failure` / `rewind_import_failure`) converts CI logs or JUnit XML into offline `capsule-v2.bin`, `ExpectedSignature`, and optional `FaultSpec`. **Capsule reproduction** (`repro`) drives the 7-stage Flake-vs-Consistent pipeline across environment parity, infrastructure triage, baseline/order probing, sketch-guided schedule search, and counterfactual proof (`prove`), while `classify-diff` / `rewind_classify_diff` separates PR regressions from pre-existing flakes.

1. **Capture or import**: Enable always-on failure capture (`install-gradle --always-on`, `install-maven --always-on`, `install-pytest --always-on`; use `--status` / `--uninstall` to inspect or remove), or import an existing CI log / JUnit XML into `capsule-v2.bin` via `import-failure` / `rewind_import_failure`.
2. **Reproduce from capsule**: Run `repro --last`, `repro <capsule-path>`, or `rewind_repro` (accepting `capsule-v2.bin` or `capsule-v1.json`), and check `envMismatches` first when crossing machines or CI runners.
3. **Follow the verdict**:
   - `flake_proven` / `deterministic_failure`: Inspect `[PROVEN]` vs `[candidate]` `culpritRanges` via `where` / `rewind_where` before editing (optionally run `classify-diff` / `rewind_classify_diff` to separate PR regressions from pre-existing flakes); apply the fix, confirm `prove --verify` -> `FIXED`, and pass **`seeds >= 200`** (`failed == 0` over `valid_runs`) plus the uninstrumented suite.
   - `infrastructure`: Resolve the flagged environment/tooling issue (`triage`) before blaming test logic (or use `rewind-boundary` for `--port-isolation` or hermetic JDKs).
   - All-pass / `flake_suspected` / `inconclusive`: Run `why-no-repro` / `rewind_why_no_repro` (with optional `--capsule` comparison) across the 7 control-plane checks and close any unmanaged boundary or environment mismatch.

## SOT Pointers

- **CLI self-help**: `rewind <cmd> --help` for `repro`, `import-failure`, `why-no-repro`, `install-gradle`, `install-maven`, `install-pytest`, `classify-diff`, `triage`, `where`, `prove`, and `check`.
- **MCP tool schemas**: `rewind_repro`, `rewind_import_failure`, `rewind_why_no_repro`, `rewind_classify_diff`, `rewind_where`, `rewind_prove`, and `rewind_check`.
