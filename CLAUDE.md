# Rewind (`rewindjvm` / `rewindpy`) — Claude Code Guide

Deterministic concurrency testing, virtual-clock simulation, SHA-256 `eventHash`
replay, deciding-step binary search, and step-level schedule forking for **JVM**
(`rewindjvm`, Java 17, Gradle 8.12), **Python** (`rewindpy`, `uv`, CPython 3.12+/3.13 with GIL),
and **Bazel 9**.

## Repository Map

- `crates/rewind-core`: `run.json` v1, LEB128 `schedule.bin`, canonical `events.jsonl` + SHA-256 `eventHash`, SplitMix64, PCT(`depth=3`)/Random schedulers, deciding-step binary search (`analysis.rs`), run store (`.rewind-rt/runs`).
- `crates/rewind-cli`, `crates/rewind-cli-common`, `crates/rewindjvm-cli`, `crates/rewindpy-cli`: unified `rewind` CLI plus `rewindjvm` & `rewindpy` CLIs (`triage`, `diagnose`, `check`, `replay`, `fork`, `events`, `ls`).
- `crates/rewind-mcp`: Shared MCP stdio server (`rewind-mcp`) backing Claude Code, Antigravity, and GitHub Copilot CLI.
- `java/rewind-agent` & `java/rewind-gradle-plugin`: ASM `-javaagent` (`rewind-agent-all.jar`) + Gradle `dev.rewind.jvm` plugin (Level 1 `rewindCheck`/`rewindReplay`/`rewindFork`, Level 2 `rewindTaskOrder`/`rewindCheckBuild`).
- `python/src/rewindpy`: PEP 669 (`sys.monitoring`) preemption, patched `threading`/`queue`/`time`/`random`, `pytest11` plugin (`--rewind`).
- `bazel/rules_rewind`: Bazel 9 Bzlmod rules (`--config=rewind`).
- `skills/`: Canonical agent skills (`rewind-debug`, `rewind-gradle-build`).

## Build & Test Commands

- Build Rust binaries (including `rewind-mcp`) + Java agent/plugin: `./scripts/build_all.sh`
- Rust workspace tests (includes `rewind-mcp` stdio integration tests): `cargo test --workspace`
- Verify plugin skill/agent sync (zero copy-paste drift): `./scripts/sync_plugin_assets.sh --check`
- Example suites:
  - Python (`examples/py-uv-project`): `uv run pytest -q` and `../../target/release/rewindpy check --seeds 200 --jobs 4 ...`
  - Gradle (`examples/jvm-gradle-project`): `./gradlew test`, `./gradlew rewindCheck`, `./gradlew rewindCheckBuild -Prewind.buildTasks=... -Prewind.seeds=8`
  - Bazel (`examples/bazel-project`): `bazel test --config=rewind //...`

## Mandatory Rewind MCP Debugging Rules

1. **Triage & reproduce via MCP**: Run `rewind triage` first to classify order dependencies, infra/OOM failures, `harness_error` (agent/worker failed before the test ran, not a test bug), or zero-step boundary escapes before spending 200 seeds; call `rewind_check(target=..., seeds=50)` (or `rewind_gradle_check_build` for Gradle build-order flakes, or `rewind_ls` for existing runs).
2. **Call `rewind_where` before editing**: Pass `run_id` + `decidingStep` to `rewind_where` before modifying any file. Never dump raw `events.jsonl` via `Read`/`cat`.
3. **Keep `rewind_events` tight**: Only call `rewind_events` when `rewind_where` lacks earlier/later lock or clock context, bounded to `<= 30` steps or filtered by `thread`/`kind`/`resource`.
4. **Verify fixes quantitatively**:
   - Concurrency fix -> `rewind_check(..., seeds=200)` (`failed == 0`, guided by confidence bounds and adaptive seed scaling when pre-fix failure rates are low) + uninstrumented suite.
   - Gradle build fix -> `rewind_gradle_check_build(..., seeds=10)` (`failed == 0`, `output_variants <= 1`).
5. **Maintain canonical skills**: Edit only `skills/*/SKILL.md` (and `plugins/copilot/com.github.copilot/agents/rewind.agent.md`), then run `./scripts/sync_plugin_assets.sh`.
