---
name: rewind-repro
description: >-
  Manage failure-only always-on profiling for Gradle and pytest
  (`install-gradle --always-on`, `install-pytest --always-on`; Maven
  `install-maven` only reports or repairs, its extension is not shipped), import CI logs or JUnit XML via
  `import-failure`, reproduce failures from `capsule-v1.json` (6-stage
  pipeline) and imported `capsule-v2.bin` anchors, separate `[PROVEN]` from
  `[candidate]` culprit source ranges, and diagnose all-pass runs
  (`why-no-repro`). Route direct single-suite test debugging without a capsule
  to `rewind-debug`, Gradle build/task/cache diagnosis to `rewind-gradle-build`,
  and opt-in boundary controls to `rewind-boundary`.
compatibility: "Requires rewind / rewind-mcp on PATH; Gradle/Maven capsules require Java 17+."
---

# Rewind Failure Capsule Reproduction & No-Repro Diagnosis

## Goal & Proof Bar

Reproduce failed CI or local Gradle, Maven, and pytest builds/tests directly from captured `capsule-v1.json` (`rewind-capsule/v1`) snapshots, or from a `capsule-v2.bin` failure anchor synthesized offline from CI logs/JUnit XML (`import-failure`), without manually reconstructing classpaths, JVM flags, or schedule seeds.

- **Clear verdict & mismatch visibility**: `repro` / `rewind_repro` runs a 6-stage pipeline (environment parity, infrastructure triage, uninstrumented reruns, order probe + sketch-guided schedule search, causal proof, culprit attribution), reporting cross-machine `envMismatches` (OS, JDK, CPU, classpath) and a structured verdict: `deterministic_failure`, `flake_proven` (`schedule` | `order` | `environment` | `time`), `flake_suspected`, `infrastructure`, or `inconclusive`.
- **Ranked culprit ranges**: Separate `[PROVEN]` (`rewind-proof/v1`) from `[candidate]` `culpritRanges`, and inspect `where` / `rewind_where` before editing source code.
- **No-repro explanation & proof bar**: When reruns stay green, `why-no-repro` / `rewind_why_no_repro` audits all 7 control-plane checks. After fixing the culprit, pass **`seeds >= 200`** (`failed == 0` over `valid_runs`), `prove --verify` -> `FIXED`, plus the uninstrumented suite.

## Mental Model & Decision Flow

**Always-on failure-only profiling** for Gradle and pytest (`install-gradle --always-on`, `install-pytest --always-on`; check state with `--status` or remove with `--uninstall`) keeps green runs at zero disk writes via in-memory ring buffers and persists failure capsules only on failure (`-Prewind.profile=off` / `REWIND_PROFILE=off` disables per Gradle build). Maven always-on capture is **not available**: the Rewind Maven extension is not shipped, so `install-maven --always-on` refuses and writes nothing unless that jar is already in the local Maven repository; if `install-maven --status` shows `resolvable=false`, run `install-maven --uninstall`. For Maven, import Surefire XML with `import-failure` or run the test with `check`. **Zero-install CI import** (`import-failure` / `rewind_import_failure`) converts CI logs or JUnit XML into an offline `capsule-v2.bin` failure anchor (test id, exception, frames; **no launch inputs**), `ExpectedSignature`, and optional `FaultSpec` (several JUnit failures: the first is exported unless `--select <N|TEST_ID>`). **Capsule reproduction** (`repro`) drives the 6-stage pipeline across environment parity, infrastructure triage, uninstrumented reruns, order probing, sketch-guided schedule search, and counterfactual proof (`prove`). For a `capsule-v2.bin` it builds the launch locally for a JVM test (`--cp` or `--dir` resolution, local JDK; `--target <pkg.Class#method>` when the log named no test); an unknown target, a pytest node id, or an unresolvable classpath yields a `diagnosis_only:` inconclusive report with runnable `next` commands (pytest: `check --signature-file`). The synthesized `FaultSpec` is not applied by `repro`; pass it to `check --fault-spec`. Meanwhile `classify-diff` / `rewind_classify_diff` separates PR regressions from pre-existing flakes.

1. **Capture or import**: Enable always-on failure capture (`install-gradle --always-on`, `install-pytest --always-on`; not Maven, see above; use `--status` / `--uninstall` to inspect or remove), or import an existing CI log / JUnit XML into `capsule-v2.bin` via `import-failure` / `rewind_import_failure`.
2. **Reproduce from capsule**: Run `repro --last`, `repro <capsule-path>`, or `rewind_repro` (accepting `capsule-v1.json`, `rewind-bazel-capsule.json`, or `capsule-v2.bin` with `--dir`/`--cp`/`--target` as needed), and check `envMismatches` first when crossing machines or CI runners.
3. **Follow the verdict**:
   - `flake_proven` / `deterministic_failure`: Inspect `[PROVEN]` vs `[candidate]` `culpritRanges` via `where` / `rewind_where` before editing (optionally run `classify-diff` / `rewind_classify_diff` to separate PR regressions from pre-existing flakes); apply the fix, confirm `prove --verify` -> `FIXED`, and pass **`seeds >= 200`** (`failed == 0` over `valid_runs`) plus the uninstrumented suite.
   - `infrastructure`: Resolve the flagged environment/tooling issue (`triage`) before blaming test logic (or use `rewind-boundary` for `--port-isolation` or hermetic JDKs).
   - All-pass / `flake_suspected` / `inconclusive`: Run `why-no-repro` / `rewind_why_no_repro` (with optional `--capsule` comparison) across the 7 control-plane checks and close any unmanaged boundary or environment mismatch.

## SOT Pointers

- **CLI self-help**: `rewind <cmd> --help` for `repro`, `import-failure`, `why-no-repro`, `install-gradle`, `install-maven`, `install-pytest`, `classify-diff`, `triage`, `where`, `prove`, and `check`.
- **MCP tool schemas**: `rewind_repro`, `rewind_import_failure`, `rewind_why_no_repro`, `rewind_classify_diff`, `rewind_where`, `rewind_prove`, and `rewind_check`.
