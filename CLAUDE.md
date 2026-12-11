# Rewind (`rewindjvm` / `rewindpy`) — Claude Code Guide

Deterministic concurrency testing, virtual-clock simulation, SHA-256 `eventHash` replay, counterfactual proofs, boundary controls, and flaky Gradle build verification for **JVM** (Java 17+, Gradle 8.12), **Python** (`uv`, CPython 3.12+/3.13), and **Bazel 9**.

## Repository Map

- `crates/rewind-core`: `run.json` v1, LEB128 `schedule.bin`, canonical `events.jsonl` + SHA-256 `eventHash`, SplitMix64, PCT/random/guided/exhaustive schedulers, deciding-step binary search, run store (`.rewind-rt/runs`).
- `crates/rewind-cli`, `crates/rewind-cli-common`, `crates/rewindjvm-cli`, `crates/rewindpy-cli`: unified `rewind` CLI (49 subcommands; run `rewind --help` / `rewind <cmd> --help` as SOT) plus `rewindjvm` & `rewindpy`.
- `crates/rewind-mcp`: Shared MCP stdio server (`rewind-mcp`, 11 tools) backing Claude Code, Antigravity, and GitHub Copilot CLI.
- `java/rewind-diagnose-plugin`, `java/rewind-agent` & `java/rewind-gradle-plugin`: Layer 0 `dev.rewind.diagnose`, Layer 1 ASM `-javaagent` (`rewind-agent-all.jar`), Layer 2 `dev.rewind.jvm` + failure-only `RewindProfilePlugin`.
- `python/src/rewindpy`: PEP 669 (`sys.monitoring`) preemption, patched `threading`/`queue`/`time`/`random`, `pytest11` plugin (`--rewind`).
- `bazel/rules_rewind`: Bazel 9 Bzlmod rules (`--config=rewind`).
- `skills/`: Canonical agent skills (`rewind-debug`, `rewind-gradle-build`, `rewind-repro`, `rewind-boundary`).

## Build & Test Commands

- Build Rust binaries (including `rewind-mcp`) + Java agent/plugins: `./scripts/build_all.sh`
- Rust workspace tests (includes `rewind-mcp` stdio integration tests): `cargo test --workspace`
- Verify plugin skill/agent sync (zero drift): `./scripts/sync_plugin_assets.sh --check`
- Example suites:
  - Python (`examples/py-uv-project`): `uv run pytest -q` and `rewind check --seeds 200 --jobs 2 -- tests/test_counter.py::test_counter_fixed`
  - Gradle (`examples/jvm-gradle-project`): `./gradlew --no-daemon --max-workers=2 test`, `./gradlew rewindCheck`, `./gradlew rewindCheckBuild -Prewind.buildTasks=:subproject-a:produceSharedArtifact,:subproject-b:consumeSharedArtifactFixed -Prewind.seeds=10`
  - Bazel (`examples/bazel-project`): `bazel test --config=rewind //...`

## Mandatory Rewind MCP Debugging Rules

1. **Route via skills & CLI/MCP SOT**: Activate the matching skill (`rewind-debug`, `rewind-gradle-build`, `rewind-repro`, or `rewind-boundary`) and consult `rewind --help` / `rewind <cmd> --help` plus MCP tool schemas as SOT instead of guessing flags.
2. **Triage & reproduce via MCP**: Run `rewind triage` (routing `statistical_hypothesis` to RNG/alpha pinning and `environment_failure` to collision/resource fixes) and inspect via `rewind_repro`, `rewind_gradle_diagnose`, `rewind_gradle_check_build`, `rewind_ls`, or `rewind_check`. On all-pass/`target_not_reached`, call `rewind_why_no_repro`.
3. **Localize before editing**: Call `rewind_where` at `decidingStep` before editing source code. Never dump raw `events.jsonl` or `schedule.txt`; keep `rewind_events` bounded (`<= 30` steps). `decidingStep == 0` is deterministic single-threaded **only** when `steps > 0`, `replayable == true`, and `unmanaged_threads_observed` is 0/absent—otherwise execution escaped Rewind's managed boundary.
4. **Verify fixes quantitatively**:
   - Concurrency fix -> `rewind_check(..., seeds=200)` (`failed == 0`, 95% CI strictly over 6-class `OutcomeBreakdown` `valid_runs = target_pass + target_failure`) + uninstrumented suite.
   - Gradle build fix -> `rewind_gradle_check_build(..., seeds=10)` (`failed == 0`, `output_variants <= 1`).
   - Counterfactual proofs -> verify saved `proof.json` via `rewind_prove(verify=...)` (`FIXED`).
   - Never suppress `unmanaged_error` or `divergence`; treat `harness_error` as a pre-test agent/worker failure.
5. **Maintain canonical skills**: Edit only `skills/*/SKILL.md` and `plugins/copilot/com.github.copilot/agents/rewind.agent.md`, then run `./scripts/sync_plugin_assets.sh`.
